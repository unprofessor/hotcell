//! Filesystem isolation and the two sandbox permission profiles.
//!
//! Both the provisioner and the agent run inside bubblewrap (`bwrap`) with
//! the cell's provisioned rootfs bind-mounted as `/`. They differ in *risk
//! profile* — the permissions model that separates a trusted, developer-
//! authored provisioner from an untrusted, LLM-directed agent:
//!
//! |                       | Provisioning profile | Agent profile |
//! |-----------------------|----------------------|---------------|
//! | Cell rootfs (`/`)     | read-write           | read-write    |
//! | Base system dirs      | read-only            | read-only     |
//! | Declared host paths   | read-only, staged    | **none**      |
//! | Cellfile directory    | read-only, staged    | **none**      |
//! | Network               | shared (egress)      | offline/firewall |
//! | Environment           | host env + controls  | clean (declared only) |
//!
//! The provisioner may bootstrap (read host tools, fetch packages); the agent
//! may not. Neither can write to the host — all host binds are read-only.
//! Mirrors the `ProvisionerRunsInCell`, `BootstrapRiskProfile`,
//! `ProvisionerCannotWriteHost`, `ProvisionerCleanEnvironment`,
//! `FilesystemIsolation`, and `ProvisionedEnvironment` guarantees.
//!
//! ## Host-path staging
//!
//! Host paths (the Cellfile directory and `host-path` entries) are
//! bind-mounted under a neutral staging prefix ([`HOST_STAGING_DIR`], `/hotcell`)
//! rather than at their original absolute host paths. This is critical: bwrap
//! creates intermediate directories in the rootfs for bind targets whose paths
//! do not already exist, and those stubs persist after the sandbox exits. If
//! host paths were bound at their original locations (e.g. `/home/user/.pi`),
//! the rootfs would inherit a `/home/user/...` skeleton that leaks the host
//! username and directory structure to the agent. Staging under `/hotcell`
//! confines all such stubs to a single directory that the caller removes from
//! the rootfs after provisioning completes.

use std::path::{Component, Path, PathBuf};
use std::process::Command;

/// One bubblewrap argument: a flag plus the values it consumes.
///
/// The builders compose commands as `Argument`s so the structure is explicit
/// (a flag and its values) rather than a flat argv. The execution plan
/// renders one line per argument, and [`collapse`] flattens the list into the
/// `Command` that actually runs — so the rendered `--flag v1 v2` and the
/// executed argv are the same thing, symbolically and concretely.
///
/// The flag may also be `--`, the separator between bwrap's options and the
/// command it runs inside the sandbox; its values are that command and its
/// arguments.
#[derive(Debug, Clone)]
pub struct Argument {
    /// The flag, e.g. `--bind`, `--setenv`, or `--` (the command separator).
    pub flag: String,
    /// Values following the flag, e.g. the source and target of a bind.
    pub values: Vec<String>,
}

impl Argument {
    /// Compose a flag and the values it consumes.
    pub fn new(flag: &str, values: impl IntoIterator<Item = String>) -> Argument {
        Argument {
            flag: flag.to_string(),
            values: values.into_iter().collect(),
        }
    }
}

/// Collapse planned arguments into an executable `Command`, preserving argv
/// order (flag first, then its values, then the next flag). This is the only
/// place a `bwrap` `Command` is constructed from an argument list.
pub fn collapse(arguments: &[Argument]) -> Command {
    let mut cmd = Command::new("bwrap");
    for arg in arguments {
        cmd.arg(&arg.flag);
        for value in &arg.values {
            cmd.arg(value);
        }
    }
    cmd
}

/// In-sandbox mount point for the bind-mounted hotcell binary, used as the
/// forwarder supervisor when a network bridge is active. Lives outside the
/// cell rootfs proper so the agent cannot see or tamper with the supervisor
/// binary (the bind is read-only).
const FORWARDER_BIN: &str = "/hotcell-fwd";

/// In-sandbox mount point for the shared Unix-socket bridge directory.
/// Bind-mounted read-only from a cell-scoped host directory so the agent can
/// neither write to nor replace the bridge socket (it can only be connected
/// to by the in-namespace forwarder, which is hotcell-owned code).
pub const BRIDGE_DIR: &str = "/hotcell-bridge";

/// Base-system directories layered read-only on top of the cell rootfs in
/// both profiles. Provisioners should install tools under paths these do not
/// shadow (e.g. `/opt`, `/work`, `/home`).
const BASE_RO_BINDS: &[(&str, &str)] = &[
    ("/usr", "/usr"),
    ("/lib", "/lib"),
    ("/lib64", "/lib64"),
    ("/bin", "/bin"),
    ("/etc", "/etc"),
];

/// Neutral staging prefix inside the provisioning sandbox. The Cellfile
/// directory is mounted at `{prefix}/cellfile` and each declared host path at
/// `{prefix}/host/<original>`. The caller removes `{cell_root}/{prefix}` from
/// the rootfs after provisioning so no host-path stubs leak to the agent.
pub const HOST_STAGING_DIR: &str = "/hotcell";

/// Expand a leading `~` to the caller's `HOME`. bwrap requires absolute paths.
pub fn expand_home(path: &str) -> PathBuf {
    if let Some(rest) = path.strip_prefix("~/") {
        if let Some(home) = std::env::var_os("HOME") {
            return PathBuf::from(home).join(rest);
        }
    }
    if path == "~" {
        if let Some(home) = std::env::var_os("HOME") {
            return PathBuf::from(home);
        }
    }
    PathBuf::from(path)
}

/// Make a host-side path absolute against hotcell's current working
/// directory, without touching the filesystem.
///
/// bwrap resolves relative bind sources against its own cwd at exec time —
/// the same cwd hotcell runs in — so the absolute form is behaviourally
/// identical, while the displayed plan is unambiguous and the copy-pasted
/// command works from any directory. `~`-expansion is handled separately by
/// [`expand_home`]. `.` components from joins are dropped lexically; `..`
/// is preserved, since resolving it correctly would need the filesystem.
pub fn absolutize(path: &Path) -> PathBuf {
    if path.is_absolute() {
        return path.to_path_buf();
    }
    let Ok(cwd) = std::env::current_dir() else {
        return path.to_path_buf();
    };
    let mut abs = cwd;
    for component in path.components() {
        match component {
            Component::CurDir => {}
            other => abs.push(other.as_os_str()),
        }
    }
    abs
}

/// Build the **provisioning** profile command: the provisioner runs inside
/// the cell rootfs (`cell_fs` as `/`), with read-only access to the Cellfile
/// directory and the declared host bootstrap paths — all staged under
/// [`HOST_STAGING_DIR`] so no host-path stubs are left in the rootfs. Network
/// is shared; the environment is the host's plus the given control/env vars.
///
/// `script_rel` is the provision script path relative to the Cellfile
/// directory (e.g. `./provision.sh`); it is executed as
/// `{HOST_STAGING_DIR}/cellfile/<script_rel>` inside the sandbox.
///
/// The sandbox sets these staging variables (in addition to `control_env`):
/// - `HOTCELL_CELLFILE_DIR`: `{prefix}/cellfile` — the in-sandbox Cellfile dir.
/// - `HOTCELL_HOST_ROOT`: `{prefix}/host` — root of the staged host-path tree.
/// - `HOTCELL_HOST_HOME`: `{prefix}/host/<host HOME>` — the staged host home,
///   for scripts that copy config from `~/.pi` etc. (only meaningful when the
///   host HOME is a declared or implied bootstrap path).
///
/// The returned list ends with `Argument { flag: "--", values: [script] }`:
/// the `--` separator makes bwrap treat the script as its command, not as
/// another option.
pub fn build_provisioning_command(
    cell_fs: &Path,
    cellfile_directory: &Path,
    host_paths: &[String],
    control_env: &[(String, String)],
    script_rel: &str,
) -> Vec<Argument> {
    let cell_fs_str = absolutize(cell_fs)
        .to_str()
        .expect("cell rootfs path must be valid UTF-8")
        .to_string();
    let cellfile_dir_str = absolutize(cellfile_directory)
        .to_str()
        .expect("cellfile directory must be valid UTF-8")
        .to_string();

    let staging = HOST_STAGING_DIR;
    let cellfile_mount = format!("{staging}/cellfile");
    let host_root = format!("{staging}/host");
    let script_in_sandbox = {
        let rel = script_rel.trim_start_matches("./");
        format!("{cellfile_mount}/{rel}")
    };

    let mut arguments: Vec<Argument> = Vec::new();

    // Cell rootfs as the sandbox root, read-write.
    arguments.push(Argument::new("--bind", [cell_fs_str, "/".to_string()]));
    // Read-only base system.
    for (src, dst) in BASE_RO_BINDS {
        arguments.push(Argument::new(
            "--ro-bind",
            [src.to_string(), dst.to_string()],
        ));
    }
    // Fresh /tmp, /proc, /dev — before the staged binds below so that a
    // Cellfile/host path under /tmp is not masked (bwrap applies ops in order).
    arguments.push(Argument::new("--tmpfs", ["/tmp".to_string()]));
    arguments.push(Argument::new("--proc", ["/proc".to_string()]));
    arguments.push(Argument::new("--dev", ["/dev".to_string()]));

    // Stage the Cellfile directory read-only under the staging prefix so the
    // provision script and project-relative seeds resolve without leaving a
    // host-path skeleton in the rootfs.
    arguments.push(Argument::new(
        "--ro-bind",
        [cellfile_dir_str, cellfile_mount.clone()],
    ));

    // Stage each declared host bootstrap path read-only under
    // {staging}/host/<original absolute path>. These are the provisioner's
    // privilege; the agent never sees them.
    for hp in host_paths {
        let resolved = absolutize(&expand_home(hp));
        if let Some(s) = resolved.to_str() {
            let target = format!("{host_root}{s}");
            arguments.push(Argument::new("--ro-bind", [s.to_string(), target]));
        }
    }

    arguments.push(Argument::new("--unshare-pid", []));
    arguments.push(Argument::new("--share-net", []));
    arguments.push(Argument::new("--die-with-parent", []));
    arguments.push(Argument::new("--chdir", [cellfile_mount.clone()]));

    // Staging variables (encapsulate the staging scheme here).
    let host_home = std::env::var("HOME").unwrap_or_default();
    let host_home_staged = format!("{host_root}{host_home}");
    arguments.push(Argument::new(
        "--setenv",
        ["HOTCELL_CELLFILE_DIR".to_string(), cellfile_mount],
    ));
    arguments.push(Argument::new(
        "--setenv",
        ["HOTCELL_HOST_ROOT".to_string(), host_root],
    ));
    arguments.push(Argument::new(
        "--setenv",
        ["HOTCELL_HOST_HOME".to_string(), host_home_staged],
    ));

    // Caller-supplied control/env vars (HOTCELL_*, HOME override, etc.).
    for (k, v) in control_env {
        arguments.push(Argument::new("--setenv", [k.clone(), v.clone()]));
    }

    // The command bwrap runs inside the sandbox: the provision script.
    arguments.push(Argument::new("--", [script_in_sandbox]));
    arguments
}

/// Remove the host-path staging directory from the cell rootfs after
/// provisioning, so no host-path stubs leak into the agent's view. Safe to
/// call when the staging dir does not exist (e.g. the no-op provisioner).
pub fn clean_staging(cell_fs: &Path) {
    let staging = cell_fs.join(HOST_STAGING_DIR.trim_start_matches('/'));
    if staging.exists() {
        // Best-effort: a failure here leaves harmless empty stubs under
        // /hotcell, which the agent can see but which reveal no host state
        // beyond the staging prefix itself.
        let _ = std::fs::remove_dir_all(&staging);
    }
}

/// Configuration for the loopback-only network bridge used when a cell has
/// a non-empty network policy.
///
/// The agent runs in a `bwrap --unshare-net` namespace, so the kernel gives
/// it *only* a private loopback interface — non-loopback egress is
/// `ENETUNREACH` with no route to tamper with. To let the agent reach the
/// host-side firewall proxy without exposing any network route, a tiny
/// in-namespace forwarder (the hotcell binary itself, re-invoked as
/// `hotcell fwd`) listens on the namespace's `127.0.0.1` and relays bytes to
/// a Unix-domain socket. That socket lives in [`host_bridge_dir`] on the host
/// (bind-mounted read-only into the sandbox at [`BRIDGE_DIR`]) and is
/// connected on the host side to the firewall's TCP proxy by
/// [`crate::firewall::FirewallHandle::start_uds_bridge`].
///
/// `uds_in_sandbox` is the path the forwarder connects to (e.g.
/// `/hotcell-bridge/proxy.sock`); `host_bridge_dir` is the host-side source
/// for the read-only bind of [`BRIDGE_DIR`].
#[derive(Debug, Clone)]
pub struct AgentBridge {
    /// Host-side directory containing the bridge Unix socket, bind-mounted
    /// read-only into the sandbox at [`BRIDGE_DIR`]. Cell-scoped (under the
    /// cell rootfs) so no other cell or host process can squat it.
    pub host_bridge_dir: PathBuf,
    /// In-sandbox path of the bridge Unix socket, e.g.
    /// `/hotcell-bridge/proxy.sock`.
    pub uds_in_sandbox: String,
}
/// Build the **agent** profile command: the agent runs inside the cell rootfs
/// (`cell_fs` as `/`) with *no* host path access, a clean environment
/// containing only the declared `env` vars, and network access governed by
/// `bridge`.
///
/// `image_volumes` is `None` for a host-based cell, which gets the host's
/// read-only base system ([`BASE_RO_BINDS`]) over its rootfs. An
/// image-rooted cell's rootfs brings its own userland (`ImageIsTheRoot`), so
/// it gets no host base; instead each of its volumes, a host folder and the
/// path it appears at, is mounted read-write over the image
/// (`AgentWorkOutlivesTheImage`). List a volume before any volume inside it.
///
/// Network handling:
/// - `bridge = None` (empty/offline policy): `--unshare-net` is kept, so the
///   agent has no network at all — a private loopback interface only, no
///   route to the host. This is the airtight offline path.
/// - `bridge = Some(_)`: `--unshare-net` is *still* kept (the namespace has
///   only loopback, so non-loopback egress is kernel-enforced
///   `ENETUNREACH`), and an in-namespace forwarder supervisor is launched
///   instead of the agent directly. The supervisor (the hotcell binary,
///   re-invoked as `hotcell fwd` and bind-mounted read-only into the sandbox)
///   listens on the namespace's `127.0.0.1`, relays bytes to the bridge
///   Unix socket, and spawns the agent with `HTTP_PROXY`/`HTTPS_PROXY`
///   pointing at its own loopback address. See [`AgentBridge`].
///
/// The agent itself never gets a network route: it talks only to its own
/// loopback, where the hotcell-owned forwarder enforces the indirection to
/// the host firewall proxy.
///
/// The returned list always ends with `Argument { flag: "--", values:
/// [command, args...] }` — the `--` separator shuts off bwrap's option
/// parsing. With a bridge, the command is the forwarder supervisor
/// (`/hotcell-fwd fwd --uds ... -- program args`); without one it is the
/// agent program itself.
pub fn build_agent_command(
    cell_fs: &Path,
    workdir: &str,
    env: &[(String, String)],
    bridge: Option<&AgentBridge>,
    image_volumes: Option<&[(PathBuf, String)]>,
    program: &str,
    args: &[String],
) -> Vec<Argument> {
    let cell_fs_str = absolutize(cell_fs)
        .to_str()
        .expect("cell rootfs path must be valid UTF-8")
        .to_string();

    let mut arguments: Vec<Argument> = Vec::new();

    // Cell rootfs as the sandbox root.
    arguments.push(Argument::new("--bind", [cell_fs_str, "/".to_string()]));
    match image_volumes {
        // Read-only base system for a cell that doesn't bring its own.
        None => {
            for (src, dst) in BASE_RO_BINDS {
                arguments.push(Argument::new(
                    "--ro-bind",
                    [src.to_string(), dst.to_string()],
                ));
            }
        }
        Some(volumes) => {
            for (host, target) in volumes {
                let host = absolutize(host)
                    .to_str()
                    .expect("volume path must be valid UTF-8")
                    .to_string();
                arguments.push(Argument::new("--bind", [host, target.clone()]));
            }
        }
    }
    arguments.push(Argument::new("--tmpfs", ["/tmp".to_string()]));
    arguments.push(Argument::new("--proc", ["/proc".to_string()]));
    arguments.push(Argument::new("--dev", ["/dev".to_string()]));
    arguments.push(Argument::new("--unshare-pid", []));
    arguments.push(Argument::new("--unshare-net", []));
    arguments.push(Argument::new("--die-with-parent", []));
    arguments.push(Argument::new("--chdir", [workdir.to_string()]));

    if let Some(bridge) = bridge {
        // In an image-rooted cell this only runs if hotcell is statically
        // linked; `validate_oci` refuses a networked oci cell otherwise.
        // Bind-mount the hotcell binary itself read-only as the forwarder
        // supervisor. `current_exe` is the running hotcell; the cell rootfs
        // does not contain it, so we stage it out-of-band (read-only) where
        // the agent cannot modify it.
        let exe = std::env::current_exe().expect("determine hotcell executable path for forwarder");
        let exe_str = exe
            .to_str()
            .expect("hotcell executable path must be valid UTF-8")
            .to_string();
        arguments.push(Argument::new(
            "--ro-bind",
            [exe_str, FORWARDER_BIN.to_string()],
        ));
        // Bind-mount the shared bridge directory read-only so the agent can
        // neither write to nor replace the bridge socket. The forwarder
        // (hotcell-owned) connects to it; the agent never touches it.
        let bridge_host = absolutize(&bridge.host_bridge_dir)
            .to_str()
            .expect("bridge dir path must be valid UTF-8")
            .to_string();
        arguments.push(Argument::new(
            "--ro-bind",
            [bridge_host, BRIDGE_DIR.to_string()],
        ));
    }

    // Clean environment: nothing from the host leaks in. Only the declared
    // env vars are set.
    arguments.push(Argument::new("--clearenv", []));
    for (k, v) in env {
        arguments.push(Argument::new("--setenv", [k.clone(), v.clone()]));
    }

    if let Some(bridge) = bridge {
        // The command bwrap runs: the in-namespace forwarder supervisor,
        // which starts the loopback TCP->UDS relay, discovers its own port,
        // sets HTTP_PROXY/HTTPS_PROXY for the agent, and spawns the agent.
        // The `--` inside the values belongs to the forwarder's own option
        // parsing (its child is the agent program).
        let mut command = vec![
            FORWARDER_BIN.to_string(),
            "fwd".to_string(),
            "--uds".to_string(),
            bridge.uds_in_sandbox.clone(),
            "--".to_string(),
            program.to_string(),
        ];
        command.extend(args.iter().cloned());
        arguments.push(Argument::new("--", command));
    } else {
        let mut command = vec![program.to_string()];
        command.extend(args.iter().cloned());
        arguments.push(Argument::new("--", command));
    }
    arguments
}

/// Lists the extra host files to mount in the fetch sandbox: skopeo's
/// [`tool_closure`], plus the real `/etc/resolv.conf` when it's a link to a
/// file outside the base system (systemd-resolved puts it in `/run`).
pub fn fetch_host_paths(skopeo: &Path) -> anyhow::Result<Vec<PathBuf>> {
    let mut paths = tool_closure(skopeo)?;
    if let Ok(resolv) = std::fs::canonicalize("/etc/resolv.conf") {
        if !in_base_system(&resolv) {
            paths.push(resolv);
        }
    }
    Ok(paths)
}

/// Lists the files `tool` needs to run in a sandbox that only mounts the
/// base system: the binary, plus every library and loader path `ldd` prints
/// for it, leaving out paths the base system already covers.
///
/// Fails if `tool` isn't an ELF binary (e.g. a wrapper script, whose
/// dependencies `ldd` can't see) or if `ldd` reports a missing library.
pub fn tool_closure(tool: &Path) -> anyhow::Result<Vec<PathBuf>> {
    use std::io::Read;
    let tool = std::fs::canonicalize(tool)
        .map_err(|e| anyhow::anyhow!("resolve {}: {e}", tool.display()))?;
    let mut magic = [0u8; 4];
    let elf = std::fs::File::open(&tool)
        .and_then(|mut f| f.read_exact(&mut magic))
        .is_ok()
        && magic == *b"\x7fELF";
    if !elf {
        anyhow::bail!(
            "{} is not an executable binary (a wrapper script?), so hotcell can't tell \
             what it needs inside its sandbox; install a distribution package or a \
             static build instead",
            tool.display()
        );
    }
    // ldd may run the tool's loader; this is the operator's own tool, which
    // hotcell is about to run anyway.
    let ldd = Command::new("ldd")
        .arg(&tool)
        .output()
        .map_err(|e| anyhow::anyhow!("run ldd on {}: {e}", tool.display()))?;
    let listing = String::from_utf8_lossy(&ldd.stdout);
    if let Some(line) = listing.lines().find(|l| l.contains("not found")) {
        anyhow::bail!("{} can't load a library: {}", tool.display(), line.trim());
    }
    let mut paths = vec![tool];
    for word in listing.split_whitespace() {
        let path = Path::new(word);
        if path.is_absolute() && path.exists() && !paths.iter().any(|p| p == path) {
            paths.push(path.to_path_buf());
        }
    }
    paths.retain(|p| !in_base_system(p));
    Ok(paths)
}

/// True when `path` is under a directory [`BASE_RO_BINDS`] mounts.
fn in_base_system(path: &Path) -> bool {
    BASE_RO_BINDS.iter().any(|(src, _)| path.starts_with(src))
}

/// The tag an image is stored under in a cell's OCI layout.
pub const IMAGE_TAG: &str = "hotcell";

/// Build the **image fetch** command (`ImageFetchIsolated`): `skopeo copy`
/// pulls `image` into the OCI layout at `store`, in a sandbox of its own.
/// It shares the network and sees the host base system read-only (its
/// libraries, CA certificates, registry config), the trust `policy` and the
/// registry login `authfile` read-only, and nothing else of the host: the
/// operator's home and the cell rootfs are not mounted. `store` is its only
/// writable path. The environment is cleared, so no host credential or
/// config variable reaches it.
///
/// `skopeo` is the tool's canonical host path, and `host_paths` the other
/// host files it needs outside the base system (see [`fetch_host_paths`]);
/// each is mounted read-only at its own path.
// shortcut: proxy variables and ~/.config/containers/registries.conf don't
// reach skopeo; pass them through if a registry is only reachable that way.
pub fn build_fetch_command(
    store: &Path,
    image: &str,
    skopeo: &Path,
    host_paths: &[PathBuf],
    policy: &Path,
    authfile: Option<&Path>,
) -> Vec<Argument> {
    let path = |p: &Path| {
        absolutize(p)
            .to_str()
            .expect("fetch paths must be valid UTF-8")
            .to_string()
    };
    let skopeo = path(skopeo);
    let policy_in_sandbox = format!("{HOST_STAGING_DIR}/policy.json");
    let authfile_in_sandbox = format!("{HOST_STAGING_DIR}/auth.json");

    let mut arguments: Vec<Argument> = Vec::new();
    for (src, dst) in BASE_RO_BINDS {
        arguments.push(Argument::new(
            "--ro-bind",
            [src.to_string(), dst.to_string()],
        ));
    }
    for host_path in host_paths {
        let host_path = path(host_path);
        arguments.push(Argument::new("--ro-bind", [host_path.clone(), host_path]));
    }
    arguments.push(Argument::new("--tmpfs", ["/tmp".to_string()]));
    arguments.push(Argument::new("--proc", ["/proc".to_string()]));
    arguments.push(Argument::new("--dev", ["/dev".to_string()]));
    arguments.push(Argument::new("--bind", [path(store), "/image".to_string()]));
    arguments.push(Argument::new(
        "--ro-bind",
        [path(policy), policy_in_sandbox.clone()],
    ));
    if let Some(authfile) = authfile {
        arguments.push(Argument::new(
            "--ro-bind",
            [path(authfile), authfile_in_sandbox.clone()],
        ));
    }
    arguments.push(Argument::new("--unshare-all", []));
    arguments.push(Argument::new("--share-net", []));
    arguments.push(Argument::new("--die-with-parent", []));
    arguments.push(Argument::new("--clearenv", []));
    arguments.push(Argument::new(
        "--setenv",
        ["PATH".to_string(), "/usr/bin:/bin".to_string()],
    ));
    arguments.push(Argument::new(
        "--setenv",
        ["HOME".to_string(), "/tmp".to_string()],
    ));

    // Never `--insecure-policy` or `--src-creds`: trust and credentials come
    // only from the files mounted above (`ImageTrustPolicyEnforced`,
    // `RegistryCredentialsStayOutOfCell`).
    let mut command = vec![
        skopeo,
        "copy".to_string(),
        "--policy".to_string(),
        policy_in_sandbox,
    ];
    if authfile.is_some() {
        command.extend(["--authfile".to_string(), authfile_in_sandbox]);
    }
    command.push(format!("docker://{image}"));
    command.push(format!("oci:/image:{IMAGE_TAG}"));
    arguments.push(Argument::new("--", command));
    arguments
}

/// Build the **image unpack** command (`ImageUnpackConfined`): `umoci raw
/// unpack --rootless` extracts the image stored at `store` into `rootfs`.
/// The sandbox has no network and mounts the host base system and the store
/// read-only; `rootfs` is its only writable path, so nothing in the image can
/// write anywhere else. The environment is cleared.
///
/// umoci adds the image's files to whatever `rootfs` already holds, so the
/// caller must empty it first. `umoci` is the tool's canonical host path, and
/// `host_paths` its [`tool_closure`], each mounted read-only at its own path.
pub fn build_unpack_command(
    store: &Path,
    rootfs: &Path,
    umoci: &Path,
    host_paths: &[PathBuf],
) -> Vec<Argument> {
    let path = |p: &Path| {
        absolutize(p)
            .to_str()
            .expect("unpack paths must be valid UTF-8")
            .to_string()
    };

    let mut arguments: Vec<Argument> = Vec::new();
    for (src, dst) in BASE_RO_BINDS {
        arguments.push(Argument::new(
            "--ro-bind",
            [src.to_string(), dst.to_string()],
        ));
    }
    for host_path in host_paths {
        let host_path = path(host_path);
        arguments.push(Argument::new("--ro-bind", [host_path.clone(), host_path]));
    }
    arguments.push(Argument::new("--tmpfs", ["/tmp".to_string()]));
    arguments.push(Argument::new("--proc", ["/proc".to_string()]));
    arguments.push(Argument::new("--dev", ["/dev".to_string()]));
    arguments.push(Argument::new(
        "--ro-bind",
        [path(store), "/image".to_string()],
    ));
    arguments.push(Argument::new(
        "--bind",
        [path(rootfs), "/rootfs".to_string()],
    ));
    arguments.push(Argument::new("--unshare-all", []));
    arguments.push(Argument::new("--die-with-parent", []));
    arguments.push(Argument::new("--clearenv", []));
    arguments.push(Argument::new(
        "--setenv",
        ["PATH".to_string(), "/usr/bin:/bin".to_string()],
    ));
    arguments.push(Argument::new(
        "--",
        [
            path(umoci),
            "raw".to_string(),
            "unpack".to_string(),
            "--rootless".to_string(),
            "--image".to_string(),
            format!("/image:{IMAGE_TAG}"),
            "/rootfs".to_string(),
        ],
    ));
    arguments
}

#[cfg(test)]
mod tests {
    use super::*;

    fn agent(cell_fs: &Path, host_base: bool, program: &str, args: &[&str]) -> Vec<Argument> {
        let args: Vec<String> = args.iter().map(|a| a.to_string()).collect();
        let volumes = (!host_base).then_some(&[][..]);
        build_agent_command(cell_fs, "/work", &[], None, volumes, program, &args)
    }

    fn ro_bind_targets(arguments: &[Argument]) -> Vec<&str> {
        arguments
            .iter()
            .filter(|a| a.flag == "--ro-bind")
            .map(|a| a.values[1].as_str())
            .collect()
    }

    #[test]
    fn an_image_rooted_agent_gets_its_volumes_read_write() {
        let volumes = [
            (PathBuf::from("/cell/home"), "/home/agent".to_string()),
            (PathBuf::from("/cell/work"), "/work".to_string()),
        ];
        let arguments = build_agent_command(
            Path::new("/cell/fs"),
            "/work",
            &[],
            None,
            Some(&volumes),
            "/bin/true",
            &[],
        );
        let binds: Vec<[&str; 2]> = arguments
            .iter()
            .filter(|a| a.flag == "--bind")
            .map(|a| [a.values[0].as_str(), a.values[1].as_str()])
            .collect();
        assert_eq!(
            binds,
            [
                ["/cell/fs", "/"],
                ["/cell/home", "/home/agent"],
                ["/cell/work", "/work"],
            ]
        );
    }

    #[test]
    fn only_host_based_cells_get_the_host_base_system() {
        let cell = Path::new("/cell");
        let base: Vec<&str> = BASE_RO_BINDS.iter().map(|(_, dst)| *dst).collect();
        assert_eq!(ro_bind_targets(&agent(cell, true, "/bin/true", &[])), base);
        assert!(ro_bind_targets(&agent(cell, false, "/bin/true", &[])).is_empty());
    }

    /// Copy `binary` and the shared libraries `ldd` reports for it into
    /// `root` at their host paths, so it runs with `root` as `/`.
    fn install_with_libs(root: &Path, binary: &Path) {
        let output = Command::new("ldd").arg(binary).output().expect("run ldd");
        let listing = String::from_utf8_lossy(&output.stdout);
        let libs = listing.lines().filter_map(|line| {
            let path = line.split("=>").last()?.split_whitespace().next()?;
            path.starts_with('/').then(|| PathBuf::from(path))
        });
        for file in std::iter::once(binary.to_path_buf()).chain(libs) {
            let target = root.join(file.strip_prefix("/").unwrap());
            std::fs::create_dir_all(target.parent().unwrap()).unwrap();
            std::fs::copy(&file, &target).unwrap();
        }
    }

    /// An image-rooted agent sees only its rootfs: the host's `/etc` is not
    /// layered in, and its own files are.
    #[test]
    fn an_image_rooted_agent_sees_its_rootfs_not_the_host() {
        let root = tempfile::tempdir().unwrap();
        let sh = std::fs::canonicalize("/bin/sh").unwrap();
        install_with_libs(root.path(), &sh);
        std::fs::create_dir_all(root.path().join("work")).unwrap();
        std::fs::write(root.path().join("image-marker"), "from-the-image").unwrap();
        assert!(
            Path::new("/etc/passwd").exists(),
            "test needs a host /etc/passwd"
        );

        let script =
            "read m < /image-marker; echo \"$m\"; [ -e /etc/passwd ] && echo host-etc-visible";
        let arguments = agent(root.path(), false, sh.to_str().unwrap(), &["-c", script]);
        let output = collapse(&arguments).output().expect("run bwrap");
        let stdout = String::from_utf8_lossy(&output.stdout);
        let stderr = String::from_utf8_lossy(&output.stderr);
        assert_eq!(stdout, "from-the-image\n", "stderr: {stderr}");
    }

    #[test]
    fn the_fetch_sandbox_sees_only_what_it_needs() {
        let arguments = build_fetch_command(
            Path::new("/store"),
            "busybox@sha256:abc",
            Path::new("/opt/bin/skopeo"),
            &[
                PathBuf::from("/opt/bin/skopeo"),
                PathBuf::from("/opt/lib/libgpgme.so.45"),
            ],
            Path::new("/etc/containers/policy.json"),
            Some(Path::new("/home/op/.docker/config.json")),
        );
        let binds: Vec<(&str, &str, &str)> = arguments
            .iter()
            .filter(|a| a.flag.ends_with("bind"))
            .map(|a| (a.flag.as_str(), a.values[0].as_str(), a.values[1].as_str()))
            .filter(|(_, src, _)| !BASE_RO_BINDS.iter().any(|(b, _)| b == src))
            .collect();
        assert_eq!(
            binds,
            [
                ("--ro-bind", "/opt/bin/skopeo", "/opt/bin/skopeo"),
                (
                    "--ro-bind",
                    "/opt/lib/libgpgme.so.45",
                    "/opt/lib/libgpgme.so.45"
                ),
                ("--bind", "/store", "/image"),
                (
                    "--ro-bind",
                    "/etc/containers/policy.json",
                    "/hotcell/policy.json"
                ),
                (
                    "--ro-bind",
                    "/home/op/.docker/config.json",
                    "/hotcell/auth.json"
                ),
            ]
        );
        assert!(arguments.iter().any(|a| a.flag == "--clearenv"));
        let command = &arguments.last().unwrap().values;
        assert_eq!(
            command[1..],
            [
                "copy",
                "--policy",
                "/hotcell/policy.json",
                "--authfile",
                "/hotcell/auth.json",
                "docker://busybox@sha256:abc",
                "oci:/image:hotcell",
            ]
        );
    }

    #[test]
    fn a_binarys_closure_leaves_out_the_base_system() {
        // A copy of /bin/true outside the base system, linking only to
        // libraries inside it.
        let dir = tempfile::tempdir().unwrap();
        let tool = dir.path().join("tool");
        std::fs::copy(std::fs::canonicalize("/bin/true").unwrap(), &tool).unwrap();
        assert_eq!(tool_closure(&tool).unwrap(), [tool.canonicalize().unwrap()]);
        assert!(tool_closure(Path::new("/bin/true")).unwrap().is_empty());
    }

    #[test]
    fn a_wrapper_script_is_refused() {
        let dir = tempfile::tempdir().unwrap();
        let tool = dir.path().join("skopeo");
        std::fs::write(&tool, "#!/bin/sh\nexec /elsewhere/skopeo \"$@\"\n").unwrap();
        let err = tool_closure(&tool).unwrap_err().to_string();
        assert!(err.contains("not an executable binary"), "{err}");
    }

    #[test]
    fn the_unpack_sandbox_writes_only_the_rootfs_and_has_no_network() {
        let arguments = build_unpack_command(
            Path::new("/store"),
            Path::new("/cell/fs"),
            Path::new("/usr/bin/umoci"),
            &[],
        );
        let binds: Vec<(&str, &str, &str)> = arguments
            .iter()
            .filter(|a| a.flag.ends_with("bind"))
            .map(|a| (a.flag.as_str(), a.values[0].as_str(), a.values[1].as_str()))
            .filter(|(_, src, _)| !BASE_RO_BINDS.iter().any(|(b, _)| b == src))
            .collect();
        assert_eq!(
            binds,
            [
                ("--ro-bind", "/store", "/image"),
                ("--bind", "/cell/fs", "/rootfs"),
            ]
        );
        assert!(arguments.iter().any(|a| a.flag == "--unshare-all"));
        assert!(!arguments.iter().any(|a| a.flag == "--share-net"));
        assert_eq!(
            arguments.last().unwrap().values,
            [
                "/usr/bin/umoci",
                "raw",
                "unpack",
                "--rootless",
                "--image",
                "/image:hotcell",
                "/rootfs",
            ]
        );
    }

    /// The canonical path of `tool`, from the variable `var` or else `PATH`.
    fn host_tool(var: &str, tool: &str) -> PathBuf {
        std::env::var_os(var)
            .map(PathBuf::from)
            .or_else(|| {
                std::env::split_paths(&std::env::var_os("PATH").unwrap())
                    .map(|dir| dir.join(tool))
                    .find(|p| p.is_file())
            })
            .unwrap_or_else(|| panic!("{tool} on PATH"))
            .canonicalize()
            .unwrap()
    }

    /// Pulls a real image and unpacks it, so it needs the network and skopeo
    /// and umoci on PATH (or their binaries in `SKOPEO` and `UMOCI`):
    /// `cargo test -- --ignored fetch`.
    #[test]
    #[ignore]
    fn fetch_and_unpack_a_pinned_image() {
        let skopeo = host_tool("SKOPEO", "skopeo");
        let host_paths = fetch_host_paths(&skopeo).unwrap();
        let dir = tempfile::tempdir().unwrap();
        let store = dir.path().join("store");
        std::fs::create_dir(&store).unwrap();
        // A test fixture: the policy under test is that one is always passed.
        let policy = dir.path().join("policy.json");
        std::fs::write(
            &policy,
            r#"{"default": [{"type": "insecureAcceptAnything"}]}"#,
        )
        .unwrap();

        let image = "docker.io/library/busybox@sha256:\
                     a7dbc319b1438115a207e11930dc4bb3e643dcb3ec0bdd694bb36cd8fad289ec";
        let status = collapse(&build_fetch_command(
            &store,
            image,
            &skopeo,
            &host_paths,
            &policy,
            None,
        ))
        .status()
        .unwrap();
        assert!(status.success());
        let index = std::fs::read_to_string(store.join("index.json")).unwrap();
        assert!(index.contains(&format!("\"{IMAGE_TAG}\"")), "{index}");

        let umoci = host_tool("UMOCI", "umoci");
        let rootfs = dir.path().join("fs");
        std::fs::create_dir(&rootfs).unwrap();
        let status = collapse(&build_unpack_command(
            &store,
            &rootfs,
            &umoci,
            &tool_closure(&umoci).unwrap(),
        ))
        .status()
        .unwrap();
        assert!(status.success());
        assert!(rootfs.join("bin/busybox").is_file());
    }
}
