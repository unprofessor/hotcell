//! Provisioning phase and its outcomes.
//!
//! Mirrors the `ProvisionSucceeds` / `ProvisionFails` rules and the
//! `ProvisioningProcess` external entity: a provisioner installs packages,
//! seeds files, configures the network firewall and environment, and reports
//! success or failure. The provisioner is **pluggable** — the Cellfile
//! declares which kind to use, and [`select_provisioner`] builds the right
//! one. The durable state transitions (marking the cell provisioned or
//! failed on disk) are handled by the [`state`](crate::state) module; a
//! provisioner only runs the work and reports the outcome.
//!
//! The provisioner **runs inside the cell's sandbox** under the *provisioning
//! profile* (see [`crate::isolation`]): the cell rootfs is bind-mounted as
//! `/`, and the provisioner gets read-only access to the Cellfile directory
//! and the declared host bootstrap paths, plus network egress. This is a
//! distinct, broader risk profile than the agent's cleanroom profile — the
//! provisioner is trusted, developer-authored code that may bootstrap; the
//! agent is not. Mirrors `ProvisionerRunsInCell`, `BootstrapRiskProfile`,
//! `ProvisionerCannotWriteHost`, and `ProvisionerCleanEnvironment`.

use std::ffi::OsString;
use std::os::unix::fs::PermissionsExt;
use std::path::{Path, PathBuf};

use sha2::{Digest, Sha256};

use crate::cell::Cell;
use crate::cellfile::{CellDeclaration, EnvSource, Provisioner as ProvisionerSpec};
use crate::isolation;
use crate::plan::PlanStep;
use crate::state;

/// Outcome of a provisioning attempt.
pub enum ProvisionOutcome {
    Succeeded(CellDeclaration),
    Failed(String),
}

/// Everything a provisioner needs to bring the cell's environment into being.
/// The sandbox command itself is NOT here — it comes from the execution
/// plan (see [`crate::plan::build_execution_plan`]) so display and execution
/// share one construction.
pub struct ProvisionContext {
    /// The cell's sandbox rootfs backing directory (`fs_dir`), bind-mounted as
    /// `/` inside the provisioning sandbox. The provisioner writes tools,
    /// files, and the working directory here.
    pub cell_root: PathBuf,
    /// The Cellfile's directory, used to resolve the provision script path
    /// for error messages.
    pub cellfile_directory: PathBuf,
    /// The in-sandbox working directory path (e.g. `/work`).
    pub workdir: String,
    /// Where an `oci` cell's image is fetched to before it's unpacked
    /// ([`state::image_dir`]).
    pub image_store: PathBuf,
}

/// A pluggable provisioner. Implementations bring a cell's environment into
/// being and report the outcome.
///
/// The declaration is passed in because the provisioner echoes it back
/// unchanged on success — the declaration is authoritative for the agent's
/// view (environment, network, workdir); a provisioner only seeds the
/// filesystem. (See the open question on whether provisioners may mutate the
/// declaration; v1 assumes not.)
///
/// `provisioning_steps` are the plan's prebuilt bwrap steps. A provisioner
/// that runs sandboxed (the `shell` kind's script, the `oci` kind's fetch and
/// unpack) executes those steps as-is rather than assembling its own
/// commands, so the displayed plan and the executed commands are the same
/// value. The host-side `none` kind gets no steps and does its work directly.
pub trait Provisioner {
    fn provision(
        &self,
        ctx: &ProvisionContext,
        declaration: &CellDeclaration,
        provisioning_steps: &[PlanStep],
    ) -> ProvisionOutcome;
}

/// Resolve the in-sandbox `workdir` to its host-side backing path under the
/// cell root. Used when preparing the rootfs from the host side (e.g. the
/// no-op provisioner creating an empty workdir).
pub fn workdir_host_path(cell_root: &Path, workdir: &str) -> PathBuf {
    let stripped = workdir.strip_prefix('/').unwrap_or(workdir);
    cell_root.join(stripped)
}

/// Select a provisioner implementation for the declared spec.
pub fn select_provisioner(spec: &ProvisionerSpec) -> anyhow::Result<Box<dyn Provisioner>> {
    match spec {
        ProvisionerSpec::None => Ok(Box::new(NoneProvisioner)),
        ProvisionerSpec::Shell { script, .. } => Ok(Box::new(ScriptProvisioner {
            script: PathBuf::from(script),
        })),
        ProvisionerSpec::Oci { .. } => Ok(Box::new(OciProvisioner)),
    }
}

/// Compute the SHA-256 digest (lowercase hex) of the provisioning inputs for
/// the declared spec, resolved against the Cellfile directory.
///
/// For the `shell` provisioner this is the digest of the script file's
/// bytes — the thing the provisioner actually executes. For the `none`
/// provisioner there is no script, so the digest is `None`; a matching
/// `None` still lets a re-run skip provisioning when the declaration is
/// unchanged. An `oci` image is identified by its digest-pinned reference,
/// which is already part of the declaration, so it has no digest here either.
pub fn provision_digest(
    cellfile_directory: &Path,
    spec: &ProvisionerSpec,
) -> anyhow::Result<Option<String>> {
    let ProvisionerSpec::Shell { script, .. } = spec else {
        return Ok(None);
    };
    let path = cellfile_directory.join(script);
    let bytes = std::fs::read(&path)?;
    let digest = Sha256::digest(&bytes);
    Ok(Some(format!("{:x}", digest)))
}

/// Validate the declared provisioner against the host. Read-only; called by
/// the plan builder so a config error fails before anything is displayed,
/// prompted, or run. (Kinds and their settings are checked when the Cellfile
/// is parsed.)
/// For an `oci` cell, returns the host tools and files the plan's fetch and
/// unpack steps use.
pub fn validate_provisioner(
    spec: &ProvisionerSpec,
    networked: bool,
) -> anyhow::Result<Option<OciHost>> {
    match spec {
        ProvisionerSpec::Oci { image } => validate_oci(
            image,
            &|key| std::env::var_os(key),
            Path::new(SYSTEM_TRUST_POLICY),
            networked && !cfg!(target_feature = "crt-static"),
        )
        .map(Some),
        ProvisionerSpec::None | ProvisionerSpec::Shell { .. } => Ok(None),
    }
}

/// What an `oci` cell's fetch and unpack steps use from the host.
#[derive(Debug)]
pub struct OciHost {
    /// skopeo's canonical path, and the other files its sandbox mounts
    /// ([`isolation::fetch_host_paths`]).
    pub skopeo: PathBuf,
    pub skopeo_paths: Vec<PathBuf>,
    /// umoci's canonical path, and its [`isolation::tool_closure`].
    pub umoci: PathBuf,
    pub umoci_paths: Vec<PathBuf>,
    /// The trust policy, and the registry login file if there is one.
    pub policy: PathBuf,
    pub authfile: Option<PathBuf>,
}

/// Host tools the `oci` provisioner runs: `skopeo` fetches, `umoci` unpacks.
const OCI_TOOLS: &[&str] = &["skopeo", "umoci"];

/// Validate an `oci` provisioner (`ImageCellValidatedEarly`): the image must
/// be digest-pinned, every tool in [`OCI_TOOLS`] must be on `env`'s `PATH`,
/// skopeo must be a binary whose libraries can be found ([`isolation::tool_closure`]),
/// there must be a trust policy, and the registry login file (if any) must
/// not need a credential helper. A networked cell runs this hotcell binary as
/// its forwarder inside the image, so `dynamic_forwarder` (a dynamically
/// linked hotcell) is refused there.
fn validate_oci(
    image: &str,
    env: &dyn Fn(&str) -> Option<OsString>,
    system_policy: &Path,
    dynamic_forwarder: bool,
) -> anyhow::Result<OciHost> {
    if !is_digest_pinned(image) {
        anyhow::bail!(
            "oci image `{image}` must be pinned to a digest, e.g. `{image}@sha256:<64 hex digits>`"
        );
    }
    let missing: Vec<&str> = OCI_TOOLS
        .iter()
        .copied()
        .filter(|tool| find_on_path(tool, env("PATH").as_deref()).is_none())
        .collect();
    if !missing.is_empty() {
        anyhow::bail!(
            "the oci provisioner needs {} on PATH; install with your package manager, \
             e.g. `apt install {}` or `dnf install {}`",
            missing.join(" and "),
            missing.join(" "),
            missing.join(" "),
        );
    }
    let tool = |name| {
        let found = find_on_path(name, env("PATH").as_deref()).expect("checked above");
        std::fs::canonicalize(&found)
            .map_err(|e| anyhow::anyhow!("resolve {}: {e}", found.display()))
    };
    let (skopeo, umoci) = (tool("skopeo")?, tool("umoci")?);
    let skopeo_paths = isolation::fetch_host_paths(&skopeo)?;
    let umoci_paths = isolation::tool_closure(&umoci)?;
    let policy = trust_policy(env, system_policy)?;
    let authfile = registry_authfile(env)?;
    if dynamic_forwarder {
        anyhow::bail!(
            "an oci cell with network access needs a statically linked hotcell, because \
             the image may not have a compatible libc; reinstall with \
             `cargo install --target x86_64-unknown-linux-musl ...`"
        );
    }
    Ok(OciHost {
        skopeo,
        skopeo_paths,
        umoci,
        umoci_paths,
        policy,
        authfile,
    })
}

/// Where skopeo looks for the system-wide trust policy.
const SYSTEM_TRUST_POLICY: &str = "/etc/containers/policy.json";

/// The image trust policy the fetch enforces (`ImageTrustPolicyEnforced`),
/// found where skopeo itself looks: the operator's
/// `$HOME/.config/containers/policy.json`, then `system`. With neither there
/// is no policy to enforce, and the fetch is refused rather than run without
/// one.
pub fn trust_policy(
    env: &dyn Fn(&str) -> Option<OsString>,
    system: &Path,
) -> anyhow::Result<PathBuf> {
    let user = env("HOME").map(|home| PathBuf::from(home).join(".config/containers/policy.json"));
    user.into_iter()
        .chain([system.to_path_buf()])
        .find(|p| p.is_file())
        .ok_or_else(|| {
            anyhow::anyhow!(
                "the oci provisioner needs an image trust policy at \
                 ~/.config/containers/policy.json or {}; see `man containers-policy.json`",
                system.display()
            )
        })
}

/// The operator's registry login file, the first that exists of those skopeo
/// reads: `$REGISTRY_AUTH_FILE`, `$XDG_RUNTIME_DIR/containers/auth.json`,
/// `$XDG_CONFIG_HOME/containers/auth.json` (default `~/.config`), and
/// `~/.docker/config.json`. `None` when there is none: public images need no
/// login. A file that delegates to a credential helper is refused, because
/// the helper would have to run inside the fetch sandbox.
// shortcut: skopeo merges logins across all of these files; we use only the
// first, so a registry logged in to via a later one is fetched anonymously.
pub fn registry_authfile(
    env: &dyn Fn(&str) -> Option<OsString>,
) -> anyhow::Result<Option<PathBuf>> {
    let home = env("HOME").map(PathBuf::from);
    let config_home = env("XDG_CONFIG_HOME")
        .map(PathBuf::from)
        .or_else(|| home.as_ref().map(|h| h.join(".config")));
    let candidates = [
        env("REGISTRY_AUTH_FILE").map(PathBuf::from),
        env("XDG_RUNTIME_DIR").map(|d| PathBuf::from(d).join("containers/auth.json")),
        config_home.map(|d| d.join("containers/auth.json")),
        home.map(|h| h.join(".docker/config.json")),
    ];
    let Some(file) = candidates.into_iter().flatten().find(|p| p.is_file()) else {
        return Ok(None);
    };
    let contents = std::fs::read(&file)
        .map_err(|e| anyhow::anyhow!("read registry login file {}: {e}", file.display()))?;
    let login: serde_json::Value = serde_json::from_slice(&contents)
        .map_err(|e| anyhow::anyhow!("parse registry login file {}: {e}", file.display()))?;
    let helpers = login.get("credsStore").is_some()
        || login
            .get("credHelpers")
            .and_then(|h| h.as_object())
            .is_some_and(|h| !h.is_empty());
    if helpers {
        anyhow::bail!(
            "registry login file {} uses a credential helper, which the oci provisioner \
             doesn't support yet; log in with `skopeo login` to store the login in the file",
            file.display()
        );
    }
    Ok(Some(file))
}

/// True when `image` ends in `@sha256:` plus 64 lowercase hex digits.
// shortcut: sha256 only; accept other OCI digest algorithms if anyone needs them.
fn is_digest_pinned(image: &str) -> bool {
    image.rsplit_once("@sha256:").is_some_and(|(name, hex)| {
        !name.is_empty()
            && hex.len() == 64
            && hex
                .bytes()
                .all(|b| b.is_ascii_digit() || (b'a'..=b'f').contains(&b))
    })
}

/// The first executable file named `tool` in a directory of `path`.
fn find_on_path(tool: &str, path: Option<&std::ffi::OsStr>) -> Option<PathBuf> {
    path.into_iter()
        .flat_map(std::env::split_paths)
        .map(|dir| dir.join(tool))
        .find(|p| {
            std::fs::metadata(p).is_ok_and(|m| m.is_file() && m.permissions().mode() & 0o111 != 0)
        })
}

/// Resolve and validate the shell provisioner's script, returning the
/// Cellfile-relative path used inside the sandbox. Enforces the checks the
/// shell provisioner used to perform at execution time (relative path,
/// exists, executable) so the plan fails fast, before display and prompt.
pub fn resolve_provision_script(cellfile_directory: &Path, script: &str) -> anyhow::Result<String> {
    let script_path = Path::new(script);
    if script_path.is_absolute() {
        anyhow::bail!(
            "provision `script` must be relative to the Cellfile directory, got absolute path `{}`",
            script_path.display()
        );
    }
    let script_host = cellfile_directory.join(script_path);
    let meta = match std::fs::metadata(&script_host) {
        Ok(m) => m,
        Err(e) => {
            return Err(anyhow::anyhow!(
                "provision script not found at {}: {e}",
                script_host.display()
            ));
        }
    };
    if meta.permissions().mode() & 0o111 == 0 {
        anyhow::bail!(
            "provision script {} is not executable — try `chmod +x`",
            script_host.display()
        );
    }
    Ok(script_path.to_string_lossy().into_owned())
}

/// Build the HOTCELL_* control environment (and the cell-local HOME) for the
/// provisioning sandbox. Single source for the plan, so the displayed
/// `--setenv` arguments are exactly what the executed sandbox receives.
pub fn provision_control_env(
    declaration: &CellDeclaration,
    workdir: &str,
) -> Vec<(String, String)> {
    // Only a literal `env HOME="..."` can be honoured here: this runs while
    // the plan is being built, and a passthrough or secret has no value yet
    // (the plan builder rejects those outright — see
    // `resolve-env-passthrough-and-secrets`).
    let agent_home = declaration
        .environment
        .iter()
        .find_map(|v| match &v.source {
            EnvSource::Literal(value) if v.key == "HOME" => Some(value.clone()),
            _ => None,
        })
        .unwrap_or_else(|| "/home/agent".to_string());
    vec![
        ("HOTCELL_CELL_ROOT".to_string(), "/".to_string()),
        ("HOTCELL_WORKDIR".to_string(), workdir.to_string()),
        ("HOTCELL_WORKDIR_HOST".to_string(), workdir.to_string()),
        ("HOME".to_string(), agent_home),
    ]
}

/// Run provisioning for a cell against its Cellfile's declaration.
///
/// Builds the provisioner from the declaration, prepares the rootfs, runs it,
/// and reports the outcome. The sandbox command comes from the execution
/// plan (the plan's `provisioning` step), never built here — display and
/// execution share one construction. The caller is responsible for
/// persisting the outcome via the [`state`](crate::state) module. After the
/// provisioner runs, the host-path staging directory is removed from the
/// rootfs so no host-path stubs leak into the agent's view.
pub fn provision(
    cell: &Cell,
    declaration: &CellDeclaration,
    plan: &crate::plan::ExecutionPlan,
) -> anyhow::Result<ProvisionOutcome> {
    let provisioner = select_provisioner(&declaration.provisioner)?;

    let cell_root = state::fs_dir(&cell.cellfile_directory, &cell.name);
    std::fs::create_dir_all(&cell_root)?;

    let workdir = crate::cellfile::WORK_ROOT.to_string();

    let ctx = ProvisionContext {
        cell_root: cell_root.clone(),
        // Script paths in error messages resolve next to the Cellfile, not
        // under the (possibly `--cell`-overridden) state root.
        cellfile_directory: cell.file_directory.clone(),
        workdir,
        image_store: state::image_dir(&cell.cellfile_directory, &cell.name),
    };

    let outcome = provisioner.provision(&ctx, declaration, &plan.provisioning);
    // Remove the host-path staging skeleton from the rootfs regardless of
    // outcome — bwrap leaves intermediate bind-target dirs behind, and we
    // don't want them (or the host username they'd embed) visible to the
    // agent.
    isolation::clean_staging(&cell_root);
    if matches!(outcome, ProvisionOutcome::Succeeded(_)) {
        for target in hidden_by_volumes(&cell_root, &plan.volumes) {
            eprintln!(
                "warning: volume mount hides image files in {target}"
            );
        }
    }
    Ok(outcome)
}

/// The volume paths where the rootfs already has something, which the volume
/// mounted there will hide from the agent: an image's own files at `/work`
/// or at the agent's home.
fn hidden_by_volumes(cell_root: &Path, volumes: &[(PathBuf, String)]) -> Vec<String> {
    volumes
        .iter()
        .map(|(_, target)| target)
        .filter(|target| {
            let path = workdir_host_path(cell_root, target);
            match std::fs::read_dir(&path) {
                Ok(mut entries) => entries.next().is_some(),
                // Not a folder: a file there is hidden too; nothing there isn't.
                Err(_) => path.symlink_metadata().is_ok(),
            }
        })
        .cloned()
        .collect()
}

/// The no-op provisioner (`kind = "none"`). It creates an empty working
/// directory on the host side and succeeds immediately. There is no process
/// to run inside the sandbox — "none" means no provisioning work. Useful for
/// cells that need nothing provisioned (e.g. running a base-system program in
/// isolation).
pub struct NoneProvisioner;

impl Provisioner for NoneProvisioner {
    fn provision(
        &self,
        ctx: &ProvisionContext,
        declaration: &CellDeclaration,
        _provisioning_steps: &[PlanStep],
    ) -> ProvisionOutcome {
        let workdir_path = workdir_host_path(&ctx.cell_root, &ctx.workdir);
        if let Err(e) = std::fs::create_dir_all(&workdir_path) {
            return ProvisionOutcome::Failed(format!(
                "create workdir {}: {e}",
                workdir_path.display()
            ));
        }
        ProvisionOutcome::Succeeded(declaration.clone())
    }
}

/// The shell-script provisioner (`kind = "shell"`). It executes the script
/// declared as the `script` property of the `provision` node
/// (`provision "shell" script="./provision.sh"`) **inside the provisioning
/// sandbox** — the
/// cell rootfs is `/`, the Cellfile directory and declared host paths are
/// read-only, and network egress is enabled. The script seeds the rootfs
/// (installing tools, copying files, creating the working directory) and must
/// exit zero on success; a nonzero exit fails provisioning.
///
/// The sandbox command comes from the execution plan (the plan's
/// `provisioning` step); this provisioner executes that exact step so
/// the displayed command and the executed command are the same value.
/// Pre-flight validation (relative path, existence, executability) and
/// the HOTCELL_* control environment are handled by the plan builder
/// ([`crate::plan::build_execution_plan`]); the script's stdout/stderr
/// stream to the developer's console (`ProvisioningLogsToConsole`).
pub struct ScriptProvisioner {
    script: PathBuf,
}

impl Provisioner for ScriptProvisioner {
    fn provision(
        &self,
        ctx: &ProvisionContext,
        declaration: &CellDeclaration,
        provisioning_steps: &[PlanStep],
    ) -> ProvisionOutcome {
        let [step] = provisioning_steps else {
            return ProvisionOutcome::Failed(
                "shell provisioner: no provisioning step in the execution plan".to_string(),
            );
        };

        let script_host = ctx.cellfile_directory.join(&self.script);
        let status = match step.command().status() {
            Ok(s) => s,
            Err(e) => {
                return ProvisionOutcome::Failed(format!(
                    "failed to run provision script {}: {e}",
                    script_host.display()
                ));
            }
        };

        if !status.success() {
            return ProvisionOutcome::Failed(format!(
                "provision script {} exited with code {}",
                script_host.display(),
                status.code().unwrap_or(-1)
            ));
        }

        ProvisionOutcome::Succeeded(declaration.clone())
    }
}

/// The OCI image provisioner (`kind = "oci"`). It runs the plan's two steps:
/// `fetch` pulls the image into the cell's image store, then `unpack`
/// extracts it into the rootfs. umoci adds to whatever the rootfs holds, so
/// after a successful fetch the rootfs is emptied first: a previous image,
/// a partial unpack and changes the agent made outside its volumes are
/// discarded (`ImageReplacedNotMixed`). The volumes live outside the rootfs
/// and are untouched. The store is a scratch area: emptied before the fetch
/// and removed once the unpack is done, whatever the outcome.
pub struct OciProvisioner;

impl Provisioner for OciProvisioner {
    fn provision(
        &self,
        ctx: &ProvisionContext,
        declaration: &CellDeclaration,
        provisioning_steps: &[PlanStep],
    ) -> ProvisionOutcome {
        let [fetch, unpack] = provisioning_steps else {
            return ProvisionOutcome::Failed(
                "oci provisioner: the execution plan has no fetch and unpack steps".to_string(),
            );
        };
        let store = &ctx.image_store;
        let _ = std::fs::remove_dir_all(store);
        if let Err(e) = std::fs::create_dir_all(store) {
            return ProvisionOutcome::Failed(format!(
                "create image store {}: {e}",
                store.display()
            ));
        }
        let run = |step: &PlanStep| match step.command().status() {
            Ok(status) if status.success() => Ok(()),
            Ok(status) => Err(format!(
                "image {} exited with code {}",
                step.label,
                status.code().unwrap_or(-1)
            )),
            Err(e) => Err(format!("failed to run image {}: {e}", step.label)),
        };
        let empty_rootfs = || {
            let root = &ctx.cell_root;
            std::fs::remove_dir_all(root)
                .or_else(|e| match e.kind() {
                    std::io::ErrorKind::NotFound => Ok(()),
                    _ => Err(e),
                })
                .and_then(|()| std::fs::create_dir_all(root))
                .map_err(|e| format!("empty the cell rootfs {}: {e}", root.display()))
        };
        let outcome = run(fetch)
            .and_then(|()| empty_rootfs())
            .and_then(|()| run(unpack));
        let _ = std::fs::remove_dir_all(store);
        match outcome {
            Ok(()) => ProvisionOutcome::Succeeded(declaration.clone()),
            Err(e) => ProvisionOutcome::Failed(e),
        }
    }
}

#[cfg(test)]
mod volume_tests {
    use super::*;

    #[test]
    fn image_files_under_a_volume_are_reported() {
        let root = tempfile::tempdir().unwrap();
        let volumes = [
            (PathBuf::from("/state/home"), "/home/agent".to_string()),
            (PathBuf::from("/state/work"), "/work".to_string()),
        ];
        assert!(hidden_by_volumes(root.path(), &volumes).is_empty());

        // An empty folder hides nothing.
        std::fs::create_dir_all(root.path().join("home/agent")).unwrap();
        std::fs::create_dir_all(root.path().join("work")).unwrap();
        assert!(hidden_by_volumes(root.path(), &volumes).is_empty());

        std::fs::write(root.path().join("work/app.js"), "").unwrap();
        assert_eq!(hidden_by_volumes(root.path(), &volumes), ["/work"]);

        std::fs::remove_dir(root.path().join("home/agent")).unwrap();
        std::fs::write(root.path().join("home/agent"), "").unwrap();
        assert_eq!(
            hidden_by_volumes(root.path(), &volumes),
            ["/home/agent", "/work"]
        );
    }
}

#[cfg(test)]
mod oci_tests {
    use super::*;

    const DIGEST: &str = "0123456789abcdef0123456789abcdef0123456789abcdef0123456789abcdef";

    #[test]
    fn digest_pinning() {
        assert!(is_digest_pinned(&format!(
            "docker.io/library/node:22@sha256:{DIGEST}"
        )));
        assert!(is_digest_pinned(&format!("node@sha256:{DIGEST}")));
        assert!(!is_digest_pinned("docker.io/library/node:22"));
        assert!(!is_digest_pinned(&format!("@sha256:{DIGEST}")));
        assert!(!is_digest_pinned(&format!("node@sha256:{}", &DIGEST[1..])));
        assert!(!is_digest_pinned(&format!(
            "node@sha256:{}",
            DIGEST.to_uppercase()
        )));
    }

    /// An environment holding only `vars`.
    fn env_of(vars: &[(&str, &Path)]) -> impl Fn(&str) -> Option<OsString> {
        let vars: Vec<(String, OsString)> = vars
            .iter()
            .map(|(k, v)| (k.to_string(), v.as_os_str().to_owned()))
            .collect();
        move |key| vars.iter().find(|(k, _)| k == key).map(|(_, v)| v.clone())
    }

    fn write(path: &Path, contents: &str) {
        std::fs::create_dir_all(path.parent().unwrap()).unwrap();
        std::fs::write(path, contents).unwrap();
    }

    const NO_SYSTEM_POLICY: &str = "/nonexistent/policy.json";

    #[test]
    fn unpinned_image_is_rejected_before_tools_are_checked() {
        let err = validate_oci("node:22", &env_of(&[]), Path::new(NO_SYSTEM_POLICY), false)
            .unwrap_err()
            .to_string();
        assert!(err.contains("must be pinned to a digest"), "{err}");
    }

    #[test]
    fn missing_tools_are_all_named() {
        let empty = tempfile::tempdir().unwrap();
        let image = format!("node@sha256:{DIGEST}");
        let env = env_of(&[("PATH", empty.path())]);
        let err = validate_oci(&image, &env, Path::new(NO_SYSTEM_POLICY), false)
            .unwrap_err()
            .to_string();
        assert!(err.contains("needs skopeo and umoci on PATH"), "{err}");
    }

    #[test]
    fn present_tools_pass_the_check() {
        let bin = tempfile::tempdir().unwrap();
        let real = std::fs::canonicalize("/bin/true").unwrap();
        for tool in OCI_TOOLS {
            std::fs::copy(&real, bin.path().join(tool)).unwrap();
        }
        // A non-executable decoy earlier on PATH must not count.
        let decoy = tempfile::tempdir().unwrap();
        std::fs::write(decoy.path().join("skopeo"), "").unwrap();
        let path = std::env::join_paths([decoy.path(), bin.path()]).unwrap();
        let home = tempfile::tempdir().unwrap();
        let env = env_of(&[("PATH", Path::new(&path)), ("HOME", home.path())]);
        let image = format!("node@sha256:{DIGEST}");
        let validate = |dynamic| validate_oci(&image, &env, Path::new(NO_SYSTEM_POLICY), dynamic);

        let err = validate(false).err().unwrap().to_string();
        assert!(err.contains("needs an image trust policy"), "{err}");

        let policy = home.path().join(".config/containers/policy.json");
        write(&policy, "{}");
        let host = validate(false).unwrap();
        assert_eq!(
            host.skopeo,
            bin.path().join("skopeo").canonicalize().unwrap()
        );
        assert_eq!(host.umoci, bin.path().join("umoci").canonicalize().unwrap());
        assert_eq!(host.policy, policy);
        assert_eq!(host.authfile, None);
        let err = validate(true).err().unwrap().to_string();
        assert!(err.contains("needs a statically linked hotcell"), "{err}");
    }

    #[test]
    fn the_operators_trust_policy_wins_over_the_systems() {
        let dir = tempfile::tempdir().unwrap();
        let system = dir.path().join("etc/policy.json");
        let user = dir.path().join("home/.config/containers/policy.json");
        write(&system, "{}");
        let env = env_of(&[("HOME", &dir.path().join("home"))]);
        assert_eq!(trust_policy(&env, &system).unwrap(), system);
        write(&user, "{}");
        assert_eq!(trust_policy(&env, &system).unwrap(), user);
    }

    #[test]
    fn the_first_registry_login_file_is_used() {
        let dir = tempfile::tempdir().unwrap();
        let home = dir.path().join("home");
        let docker = home.join(".docker/config.json");
        let podman = dir.path().join("run/containers/auth.json");
        let env = env_of(&[
            ("HOME", &home),
            ("XDG_RUNTIME_DIR", &dir.path().join("run")),
        ]);
        assert_eq!(registry_authfile(&env).unwrap(), None);

        write(&docker, r#"{"auths": {}, "credHelpers": {}}"#);
        assert_eq!(registry_authfile(&env).unwrap(), Some(docker.clone()));
        write(&podman, r#"{"auths": {}}"#);
        assert_eq!(registry_authfile(&env).unwrap(), Some(podman.clone()));

        let named = dir.path().join("named.json");
        write(&named, r#"{"auths": {}}"#);
        let env = env_of(&[("HOME", &home), ("REGISTRY_AUTH_FILE", &named)]);
        assert_eq!(registry_authfile(&env).unwrap(), Some(named));
    }

    #[test]
    fn a_registry_login_needing_a_credential_helper_is_refused() {
        let home = tempfile::tempdir().unwrap();
        let docker = home.path().join(".docker/config.json");
        let env = env_of(&[("HOME", home.path())]);
        for login in [
            r#"{"credsStore": "desktop"}"#,
            r#"{"credHelpers": {"gcr.io": "gcloud"}}"#,
        ] {
            write(&docker, login);
            let err = registry_authfile(&env).unwrap_err().to_string();
            assert!(err.contains("uses a credential helper"), "{err}");
        }
    }
}
