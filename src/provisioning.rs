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
/// `provisioning_step` is the plan's prebuilt bwrap step. A provisioner that
/// runs inside a sandbox (the `shell` kind) executes that step as-is rather
/// than assembling its own command, so the displayed plan and the executed
/// command are the same value. Host-side provisioners (the `none` kind)
/// receive `None` and do their work directly.
pub trait Provisioner {
    fn provision(
        &self,
        ctx: &ProvisionContext,
        declaration: &CellDeclaration,
        provisioning_step: Option<&PlanStep>,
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
        ProvisionerSpec::Oci { .. } => {
            anyhow::bail!("the oci provisioner is not implemented yet")
        }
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
pub fn validate_provisioner(spec: &ProvisionerSpec, networked: bool) -> anyhow::Result<()> {
    match spec {
        ProvisionerSpec::Oci { image } => validate_oci(
            image,
            std::env::var_os("PATH").as_deref(),
            networked && !cfg!(target_feature = "crt-static"),
        ),
        ProvisionerSpec::None | ProvisionerSpec::Shell { .. } => Ok(()),
    }
}

/// Host tools the `oci` provisioner runs: `skopeo` fetches, `umoci` unpacks.
const OCI_TOOLS: &[&str] = &["skopeo", "umoci"];

/// Validate an `oci` provisioner (`ImageCellValidatedEarly`): the image must
/// be digest-pinned and every tool in [`OCI_TOOLS`] must be on `path`. A
/// networked cell runs this hotcell binary as its forwarder inside the image,
/// so `dynamic_forwarder` (a dynamically linked hotcell) is refused there.
fn validate_oci(
    image: &str,
    path: Option<&std::ffi::OsStr>,
    dynamic_forwarder: bool,
) -> anyhow::Result<()> {
    if !is_digest_pinned(image) {
        anyhow::bail!(
            "oci image `{image}` must be pinned to a digest, e.g. `{image}@sha256:<64 hex digits>`"
        );
    }
    let missing: Vec<&str> = OCI_TOOLS
        .iter()
        .copied()
        .filter(|tool| !on_path(tool, path))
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
    if dynamic_forwarder {
        anyhow::bail!(
            "an oci cell with network access needs a statically linked hotcell, because \
             the image may not have a compatible libc; reinstall with \
             `cargo install --target x86_64-unknown-linux-musl ...`"
        );
    }
    // shortcut: fetch/unpack are not built yet; this keeps a valid oci cell from reaching the plan.
    anyhow::bail!("the oci provisioner is not implemented yet")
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

/// True when an executable file named `tool` is in a directory of `path`.
fn on_path(tool: &str, path: Option<&std::ffi::OsStr>) -> bool {
    path.into_iter().flat_map(std::env::split_paths).any(|dir| {
        std::fs::metadata(dir.join(tool))
            .is_ok_and(|m| m.is_file() && m.permissions().mode() & 0o111 != 0)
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

    let workdir = if declaration.workdir.is_empty() {
        "/work"
    } else {
        declaration.workdir.as_str()
    }
    .to_string();

    let ctx = ProvisionContext {
        cell_root: cell_root.clone(),
        // Script paths in error messages resolve next to the Cellfile, not
        // under the (possibly `--cell`-overridden) state root.
        cellfile_directory: cell.file_directory.clone(),
        workdir,
    };

    let outcome = provisioner.provision(&ctx, declaration, plan.provisioning.as_ref());
    // Remove the host-path staging skeleton from the rootfs regardless of
    // outcome — bwrap leaves intermediate bind-target dirs behind, and we
    // don't want them (or the host username they'd embed) visible to the
    // agent.
    isolation::clean_staging(&cell_root);
    Ok(outcome)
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
        _provisioning_step: Option<&PlanStep>,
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
        provisioning_step: Option<&PlanStep>,
    ) -> ProvisionOutcome {
        let Some(step) = provisioning_step else {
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

    #[test]
    fn unpinned_image_is_rejected_before_tools_are_checked() {
        let err = validate_oci("node:22", None, false)
            .unwrap_err()
            .to_string();
        assert!(err.contains("must be pinned to a digest"), "{err}");
    }

    #[test]
    fn missing_tools_are_all_named() {
        let empty = tempfile::tempdir().unwrap();
        let image = format!("node@sha256:{DIGEST}");
        let err = validate_oci(&image, Some(empty.path().as_os_str()), false)
            .unwrap_err()
            .to_string();
        assert!(err.contains("needs skopeo and umoci on PATH"), "{err}");
    }

    #[test]
    fn present_tools_pass_the_check() {
        let bin = tempfile::tempdir().unwrap();
        for tool in OCI_TOOLS {
            let p = bin.path().join(tool);
            std::fs::write(&p, "").unwrap();
            std::fs::set_permissions(&p, std::fs::Permissions::from_mode(0o755)).unwrap();
        }
        // A non-executable decoy earlier on PATH must not count.
        let decoy = tempfile::tempdir().unwrap();
        std::fs::write(decoy.path().join("skopeo"), "").unwrap();
        let path = std::env::join_paths([decoy.path(), bin.path()]).unwrap();
        let image = format!("node@sha256:{DIGEST}");
        let err = validate_oci(&image, Some(&path), false)
            .unwrap_err()
            .to_string();
        assert_eq!(err, "the oci provisioner is not implemented yet");

        let err = validate_oci(&image, Some(&path), true)
            .unwrap_err()
            .to_string();
        assert!(err.contains("needs a statically linked hotcell"), "{err}");
    }
}
