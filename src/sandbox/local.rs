use std::{
    collections::HashMap,
    ffi::CString,
    fs,
    io::Read,
    os::unix::{
        fs::{FileTypeExt, MetadataExt, symlink},
        process::CommandExt,
    },
    path::{Path, PathBuf},
    process::{Command as StdCommand, Stdio},
    sync::{Arc, Mutex},
    time::Duration,
};

use anyhow::{Context, Result, bail};
use async_trait::async_trait;
use landlock::{
    ABI, Access, AccessFs, PathBeneath, PathFd, Ruleset, RulesetAttr, RulesetCreatedAttr,
    RulesetStatus,
};
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use tokio::{
    process::{Child, Command as TokioCommand},
    sync::{Mutex as AsyncMutex, watch},
    time::timeout,
};
use uuid::Uuid;

use crate::sandbox::{
    SandboxBackend, SandboxBackendConfig, SandboxBackendRegistry, SandboxFile,
    SandboxInvocationContext, SandboxOutput, SandboxRequest,
};

const CHILD_SPEC_ENV: &str = "MILO_SANDBOX_CHILD_SPEC";

impl SandboxBackendRegistry {
    pub fn with_local() -> Self {
        let mut registry = Self::default();
        registry
            .register("local", |config| {
                Ok(Arc::new(LocalSandboxBackend::from_config(config)?))
            })
            .expect("register local sandbox backend");
        registry
    }
}

pub struct LocalSandboxBackend {
    config: LocalSandboxConfig,
    sessions: Arc<SessionState>,
}

#[derive(Default)]
struct SessionState {
    workspaces: Mutex<HashMap<String, Arc<SessionWorkspace>>>,
}

struct SessionWorkspace {
    root: PathBuf,
    upper: PathBuf,
    layer_lock: Mutex<()>,
    commits: CommitQueue,
}

struct CommitQueue {
    next_sequence: AsyncMutex<u64>,
    next_to_commit: watch::Sender<u64>,
}

impl CommitQueue {
    fn new() -> Self {
        let (next_to_commit, _) = watch::channel(0);
        Self {
            next_sequence: AsyncMutex::new(0),
            next_to_commit,
        }
    }

    async fn reserve(&self) -> u64 {
        let mut next_sequence = self.next_sequence.lock().await;
        let sequence = *next_sequence;
        *next_sequence += 1;
        sequence
    }

    async fn commit(&self, sequence: u64, apply: impl FnOnce() -> Result<()>) -> Result<()> {
        let mut next_to_commit = self.next_to_commit.subscribe();
        let mut apply = Some(apply);
        loop {
            if *next_to_commit.borrow() == sequence {
                let result = apply.take().expect("commit action is applied once")();
                self.next_to_commit.send_replace(sequence + 1);
                return result;
            }
            next_to_commit
                .changed()
                .await
                .expect("commit queue sender is retained by its session");
        }
    }
}

impl Drop for SessionState {
    fn drop(&mut self) {
        let workspaces = self
            .workspaces
            .get_mut()
            .expect("session workspace map mutex poisoned");
        for (_, workspace) in workspaces.drain() {
            if let Err(error) = fs::remove_dir_all(&workspace.root)
                && error.kind() != std::io::ErrorKind::NotFound
            {
                log::warn!(
                    "remove sandbox workspace {}: {error}",
                    workspace.root.display()
                );
            }
        }
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
struct ChildSpec {
    command: String,
    envs: HashMap<String, String>,
    workspace: PathBuf,
    overlay_lowers: Vec<PathBuf>,
    overlay_upper: PathBuf,
    overlay_work: PathBuf,
    timeout_seconds: u64,
    max_output_bytes: usize,
    max_memory_bytes: u64,
    max_processes: u64,
}

struct RunningSandbox {
    child: Child,
    run_root: PathBuf,
    run_upper: PathBuf,
    stdout_path: PathBuf,
    stderr_path: PathBuf,
    pid: u32,
    workspace: Arc<SessionWorkspace>,
    commit_sequence: u64,
}

#[derive(Debug, Clone, Deserialize)]
pub struct LocalSandboxConfig {
    #[serde(default = "defaults::enabled")]
    pub enabled: bool,
    #[serde(default = "defaults::workspace_dir")]
    pub workspace_dir: PathBuf,
    #[serde(default = "defaults::source_dir")]
    pub source_dir: PathBuf,
    #[serde(default = "defaults::timeout_seconds")]
    pub timeout_seconds: u64,
    #[serde(default = "defaults::max_output_bytes")]
    pub max_output_bytes: usize,
    #[serde(default = "defaults::max_memory_bytes")]
    pub max_memory_bytes: u64,
    #[serde(default = "defaults::max_processes")]
    pub max_processes: u64,
}

impl LocalSandboxBackend {
    pub fn new(config: LocalSandboxConfig) -> Self {
        Self {
            config,
            sessions: Arc::new(SessionState::default()),
        }
    }

    pub fn from_config(config: SandboxBackendConfig) -> Result<Self> {
        let mut local: LocalSandboxConfig = toml::Value::Table(config.raw)
            .try_into()
            .context("parse sandbox.local configuration")?;
        resolve_relative_paths(&mut local, &config.base_dir);
        validate_config(&local)?;
        Ok(Self::new(local))
    }

    pub fn is_enabled(&self) -> bool {
        self.config.enabled
    }

    pub async fn execute(
        &self,
        context: &SandboxInvocationContext,
        request: SandboxRequest,
    ) -> Result<SandboxOutput> {
        let timeout_seconds = request.timeout.unwrap_or(self.config.timeout_seconds);
        let mut running = self.start(context, request, timeout_seconds).await?;
        let timeout_duration = Duration::from_secs(timeout_seconds);
        let (status, timed_out) = match timeout(timeout_duration, running.child.wait()).await {
            Ok(status) => (status.context("wait for Linux sandbox")?, false),
            Err(_) => {
                kill_process_group(running.pid)?;
                (
                    running
                        .child
                        .wait()
                        .await
                        .context("reap terminated sandbox")?,
                    true,
                )
            }
        };
        let output = SandboxOutput {
            status: status.code(),
            timed_out,
            stdout: read_limited(&running.stdout_path, self.config.max_output_bytes)?,
            stderr: read_limited(&running.stderr_path, self.config.max_output_bytes)?,
        };
        let should_commit = status.success() && !timed_out;
        let run_upper = running.run_upper.clone();
        let upper = running.workspace.upper.clone();
        let workspace = running.workspace.clone();
        running
            .workspace
            .commits
            .commit(running.commit_sequence, move || {
                if should_commit {
                    let _layer_lock = workspace
                        .layer_lock
                        .lock()
                        .expect("sandbox layer lock poisoned");
                    merge_overlay_delta(&run_upper, &upper)?;
                }
                Ok(())
            })
            .await?;
        fs::remove_dir_all(&running.run_root).context("remove sandbox execution files")?;
        Ok(output)
    }

    async fn start(
        &self,
        context: &SandboxInvocationContext,
        request: SandboxRequest,
        timeout_seconds: u64,
    ) -> Result<RunningSandbox> {
        if !self.config.enabled {
            bail!("sandbox is disabled");
        }
        let workspace = self.workspace_for(context.session_id())?;
        validate_envs(&request.envs)?;
        let run_root = workspace.root.join(format!("run-{}", Uuid::new_v4()));
        fs::create_dir_all(&run_root)?;
        let run_lower = run_root.join("lower");
        let run_upper = run_root.join("upper");
        let run_work = run_root.join("work");
        let run_workspace = run_root.join("workspace");
        fs::create_dir_all(&run_lower)?;
        fs::create_dir_all(&run_upper)?;
        fs::create_dir_all(&run_work)?;
        fs::create_dir_all(&run_workspace)?;
        {
            let _layer_lock = workspace
                .layer_lock
                .lock()
                .expect("sandbox layer lock poisoned");
            copy_overlay_layer(&workspace.upper, &run_lower)?;
        }

        let stdout_path = run_root.join("stdout");
        let stderr_path = run_root.join("stderr");
        let stdout = fs::File::create(&stdout_path)?;
        let stderr = fs::File::create(&stderr_path)?;
        let spec = ChildSpec {
            command: request.command,
            envs: request.envs,
            workspace: run_workspace,
            overlay_lowers: vec![run_lower, self.config.source_dir.clone()],
            overlay_upper: run_upper.clone(),
            overlay_work: run_work,
            timeout_seconds,
            max_output_bytes: self.config.max_output_bytes,
            max_memory_bytes: self.config.max_memory_bytes,
            max_processes: self.config.max_processes,
        };
        let spec = serde_json::to_string(&spec)?;
        let helper = sandbox_helper_path()?;
        let mut command = TokioCommand::new("/usr/bin/unshare");
        command
            .args([
                "--user",
                "--map-root-user",
                "--mount",
                "--pid",
                "--ipc",
                "--uts",
                "--net",
                "--fork",
                "--mount-proc",
            ])
            .arg(helper)
            .env_clear()
            .env(CHILD_SPEC_ENV, spec)
            .stdin(Stdio::null())
            .stdout(Stdio::from(stdout))
            .stderr(Stdio::from(stderr));
        command.as_std_mut().process_group(0);

        let commit_sequence = workspace.commits.reserve().await;
        let child = match command.spawn() {
            Ok(child) => child,
            Err(error) => {
                workspace.commits.commit(commit_sequence, || Ok(())).await?;
                let _ = fs::remove_dir_all(&run_root);
                return Err(error).context("start Linux sandbox");
            }
        };
        let pid = child.id().context("sandbox child has no PID")?;
        Ok(RunningSandbox {
            child,
            run_root,
            stdout_path,
            stderr_path,
            pid,
            run_upper,
            workspace,
            commit_sequence,
        })
    }

    fn workspace_for(&self, session_id: &str) -> Result<Arc<SessionWorkspace>> {
        let mut workspaces = self
            .sessions
            .workspaces
            .lock()
            .map_err(|_| anyhow::anyhow!("sandbox session workspace map is poisoned"))?;
        if let Some(workspace) = workspaces.get(session_id) {
            return Ok(workspace.clone());
        }

        let digest = Sha256::digest(session_id.as_bytes());
        let name = digest
            .iter()
            .map(|byte| format!("{byte:02x}"))
            .collect::<String>();
        let root = self.config.workspace_dir.join("sessions").join(name);
        let workspace = Arc::new(SessionWorkspace {
            upper: root.join("upper"),
            root,
            layer_lock: Mutex::new(()),
            commits: CommitQueue::new(),
        });
        fs::create_dir_all(&workspace.upper)
            .with_context(|| format!("create sandbox upper {}", workspace.upper.display()))?;
        workspaces.insert(session_id.to_owned(), workspace.clone());
        Ok(workspace)
    }
}

#[async_trait]
impl SandboxBackend for LocalSandboxBackend {
    fn name(&self) -> &'static str {
        "local"
    }

    fn is_enabled(&self) -> bool {
        LocalSandboxBackend::is_enabled(self)
    }

    async fn execute(
        &self,
        context: &SandboxInvocationContext,
        request: SandboxRequest,
    ) -> Result<SandboxOutput> {
        LocalSandboxBackend::execute(self, context, request).await
    }

    async fn write_files(
        &self,
        context: &SandboxInvocationContext,
        files: HashMap<PathBuf, SandboxFile>,
    ) -> Result<()> {
        if !self.config.enabled {
            bail!("sandbox is disabled");
        }
        let workspace = self.workspace_for(context.session_id())?;
        let commit_sequence = workspace.commits.reserve().await;
        let upper = workspace.upper.clone();
        let workspace_for_commit = workspace.clone();
        workspace
            .commits
            .commit(commit_sequence, move || {
                let _layer_lock = workspace_for_commit
                    .layer_lock
                    .lock()
                    .expect("sandbox layer lock poisoned");
                for (path, file) in files {
                    write_workspace_file(&upper, &path, &file)?;
                }
                Ok(())
            })
            .await
    }
}

fn write_workspace_file(root: &Path, path: &Path, file: &SandboxFile) -> Result<()> {
    if path.as_os_str().is_empty()
        || path.is_absolute()
        || path
            .components()
            .any(|component| !matches!(component, std::path::Component::Normal(_)))
    {
        bail!(
            "sandbox workspace path must be a non-empty relative path: {}",
            path.display()
        );
    }
    let target = root.join(path);
    let parent = target
        .parent()
        .context("sandbox workspace file has no parent")?;
    fs::create_dir_all(parent).with_context(|| format!("create {}", parent.display()))?;
    let temporary = parent.join(format!(".milo-write-{}", Uuid::new_v4()));
    fs::write(&temporary, &file.content)
        .with_context(|| format!("write sandbox file {}", temporary.display()))?;
    let mut permissions = fs::metadata(&temporary)?.permissions();
    use std::os::unix::fs::PermissionsExt;
    permissions.set_mode(if file.executable { 0o700 } else { 0o600 });
    fs::set_permissions(&temporary, permissions)?;
    fs::rename(&temporary, &target)
        .with_context(|| format!("replace sandbox file {}", target.display()))
}

/// Clone the durable writable layer for one command's read-only lower layer.
///
/// Regular files are copied to make the snapshot stable. Overlay whiteout
/// device nodes are hard-linked because an unprivileged host process cannot
/// recreate them with `mknod`.
fn copy_overlay_layer(source: &Path, destination: &Path) -> Result<()> {
    for entry in fs::read_dir(source).with_context(|| format!("read {}", source.display()))? {
        let entry = entry.with_context(|| format!("read entry in {}", source.display()))?;
        let source = entry.path();
        let destination = destination.join(entry.file_name());
        let metadata = fs::symlink_metadata(&source)
            .with_context(|| format!("inspect overlay layer {}", source.display()))?;
        let file_type = metadata.file_type();
        if file_type.is_dir() {
            fs::create_dir(&destination)
                .with_context(|| format!("create overlay snapshot {}", destination.display()))?;
            copy_overlay_layer(&source, &destination)?;
            fs::set_permissions(&destination, metadata.permissions())
                .with_context(|| format!("set permissions on {}", destination.display()))?;
        } else if file_type.is_symlink() {
            symlink(
                fs::read_link(&source)
                    .with_context(|| format!("read symlink {}", source.display()))?,
                &destination,
            )
            .with_context(|| format!("copy symlink {}", source.display()))?;
        } else if !file_type.is_file() {
            fs::hard_link(&source, &destination)
                .with_context(|| format!("link overlay device {}", source.display()))?;
        } else {
            fs::copy(&source, &destination)
                .with_context(|| format!("copy overlay file {}", source.display()))?;
            fs::set_permissions(&destination, metadata.permissions())
                .with_context(|| format!("set permissions on {}", destination.display()))?;
        }
    }
    Ok(())
}

/// Apply one run's writable OverlayFS layer to the durable session layer.
///
/// A run layer contains only the paths it changed. Overlay whiteouts and
/// opaque directories are moved rather than recreated so their kernel-managed
/// metadata remains intact.
fn merge_overlay_delta(delta: &Path, destination: &Path) -> Result<()> {
    for entry in fs::read_dir(delta).with_context(|| format!("read {}", delta.display()))? {
        let entry = entry.with_context(|| format!("read entry in {}", delta.display()))?;
        merge_overlay_entry(&entry.path(), &destination.join(entry.file_name()))?;
    }
    Ok(())
}

fn merge_overlay_entry(source: &Path, destination: &Path) -> Result<()> {
    let metadata = fs::symlink_metadata(source)
        .with_context(|| format!("inspect overlay change {}", source.display()))?;
    let file_type = metadata.file_type();
    if is_overlay_whiteout(&metadata) || !file_type.is_dir() || overlay_is_opaque(source)? {
        remove_path(destination)?;
        let parent = destination
            .parent()
            .context("overlay destination has no parent")?;
        fs::create_dir_all(parent).with_context(|| format!("create {}", parent.display()))?;
        fs::rename(source, destination).with_context(|| {
            format!(
                "commit overlay change {} to {}",
                source.display(),
                destination.display()
            )
        })?;
        return Ok(());
    }

    fs::create_dir_all(destination)
        .with_context(|| format!("create overlay directory {}", destination.display()))?;
    for entry in fs::read_dir(source).with_context(|| format!("read {}", source.display()))? {
        let entry = entry.with_context(|| format!("read entry in {}", source.display()))?;
        merge_overlay_entry(&entry.path(), &destination.join(entry.file_name()))?;
    }
    fs::set_permissions(destination, metadata.permissions())
        .with_context(|| format!("set permissions on {}", destination.display()))
}

fn remove_path(path: &Path) -> Result<()> {
    match fs::symlink_metadata(path) {
        Ok(metadata) if metadata.file_type().is_dir() && !metadata.file_type().is_symlink() => {
            fs::remove_dir_all(path).with_context(|| format!("remove {}", path.display()))
        }
        Ok(_) => fs::remove_file(path).with_context(|| format!("remove {}", path.display())),
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ok(()),
        Err(error) => Err(error).with_context(|| format!("inspect {}", path.display())),
    }
}

fn is_overlay_whiteout(metadata: &fs::Metadata) -> bool {
    metadata.file_type().is_char_device() && metadata.rdev() == 0
}

fn overlay_is_opaque(path: &Path) -> Result<bool> {
    for name in ["trusted.overlay.opaque", "user.overlay.opaque"] {
        let c_path = cstr(path)?;
        let name = CString::new(name)?;
        let mut value = [0_u8; 16];
        let length = unsafe {
            libc::getxattr(
                c_path.as_ptr(),
                name.as_ptr(),
                value.as_mut_ptr().cast(),
                value.len(),
            )
        };
        if length >= 0 {
            return Ok(value[..length as usize].starts_with(b"y"));
        }
        match std::io::Error::last_os_error().raw_os_error() {
            Some(libc::ENODATA) | Some(libc::ENOTSUP) | Some(libc::EPERM) => {}
            _ => {
                return Err(std::io::Error::last_os_error())
                    .with_context(|| format!("read overlay opacity for {}", path.display()));
            }
        }
    }
    Ok(false)
}

fn kill_process_group(pid: u32) -> Result<()> {
    let result = unsafe { libc::kill(-(pid as i32), libc::SIGKILL) };
    if result != 0 {
        let error = std::io::Error::last_os_error();
        if error.raw_os_error() != Some(libc::ESRCH) {
            bail!("terminate sandbox process group {pid}: {error}");
        }
    }
    Ok(())
}

pub fn run_child_from_env() -> Result<()> {
    if !cfg!(target_os = "linux") {
        bail!("the local sandbox is only supported on Linux");
    }
    let spec: ChildSpec = serde_json::from_str(
        &std::env::var(CHILD_SPEC_ENV).context("read sandbox child specification")?,
    )
    .context("parse sandbox child specification")?;
    mount_private_root()?;
    mount_overlay(&spec)?;
    apply_resource_limits(&spec)?;
    apply_landlock(&spec)?;
    apply_seccomp()?;

    std::env::set_current_dir(&spec.workspace)?;
    let error = StdCommand::new("/bin/sh")
        .arg("-c")
        .arg(&spec.command)
        .env_clear()
        .envs(&spec.envs)
        .stdin(Stdio::null())
        .exec();
    Err(error).context("exec sandboxed command")
}

fn validate_envs(envs: &HashMap<String, String>) -> Result<()> {
    for (name, value) in envs {
        if name.is_empty() || name.contains('=') || name.contains('\0') {
            bail!("sandbox environment variable name is invalid: {name:?}");
        }
        if value.contains('\0') {
            bail!("sandbox environment variable {name:?} contains a NUL byte");
        }
    }
    Ok(())
}

fn sandbox_helper_path() -> Result<PathBuf> {
    let executable = std::env::current_exe().context("resolve milo executable")?;
    let helper = executable.with_file_name("milo-sandbox");
    if !helper.is_file() {
        bail!(
            "sandbox helper is missing: {} (build or install the milo-sandbox binary)",
            helper.display()
        );
    }
    Ok(helper)
}

fn read_limited(path: &Path, limit: usize) -> Result<String> {
    let mut file = fs::File::open(path)?;
    let mut bytes = Vec::with_capacity(limit.min(8192));
    file.by_ref().take(limit as u64).read_to_end(&mut bytes)?;
    Ok(String::from_utf8_lossy(&bytes).into_owned())
}

fn mount_private_root() -> Result<()> {
    let result = unsafe {
        libc::mount(
            std::ptr::null(),
            cstr("/")?.as_ptr(),
            std::ptr::null(),
            libc::MS_REC | libc::MS_PRIVATE,
            std::ptr::null(),
        )
    };
    if result != 0 {
        bail!(
            "make mount namespace private: {}",
            std::io::Error::last_os_error()
        );
    }
    Ok(())
}

fn mount_overlay(spec: &ChildSpec) -> Result<()> {
    let lowerdirs = spec
        .overlay_lowers
        .iter()
        .map(|path| path.display().to_string())
        .collect::<Vec<_>>()
        .join(":");
    let data = format!(
        "lowerdir={},upperdir={},workdir={}",
        lowerdirs,
        spec.overlay_upper.display(),
        spec.overlay_work.display()
    );
    let source = cstr("overlay")?;
    let target = cstr(&spec.workspace)?;
    let fstype = cstr("overlay")?;
    let data = CString::new(data)?;
    let result = unsafe {
        libc::mount(
            source.as_ptr(),
            target.as_ptr(),
            fstype.as_ptr(),
            0,
            data.as_ptr().cast(),
        )
    };
    if result != 0 {
        bail!(
            "mount overlay workspace: {}",
            std::io::Error::last_os_error()
        );
    }
    Ok(())
}

fn apply_landlock(spec: &ChildSpec) -> Result<()> {
    let abi = ABI::V1;
    let mut ruleset = Ruleset::default()
        .handle_access(AccessFs::from_all(abi))?
        .create()?;
    let runtime_access = AccessFs::from_read(abi) | AccessFs::Execute;
    for path in ["/usr", "/bin", "/lib", "/lib64"] {
        if Path::new(path).exists() {
            ruleset = ruleset.add_rule(PathBeneath::new(PathFd::new(path)?, runtime_access))?;
        }
    }
    ruleset = ruleset.add_rule(PathBeneath::new(
        PathFd::new(&spec.workspace)?,
        AccessFs::from_all(abi),
    ))?;
    let status = ruleset.restrict_self()?;
    if status.ruleset != RulesetStatus::FullyEnforced {
        bail!("Landlock is not fully enforced: {:?}", status.ruleset);
    }
    Ok(())
}

fn apply_resource_limits(spec: &ChildSpec) -> Result<()> {
    set_limit(libc::RLIMIT_CPU, spec.timeout_seconds)?;
    set_limit(libc::RLIMIT_FSIZE, spec.max_output_bytes as u64)?;
    set_limit(libc::RLIMIT_AS, spec.max_memory_bytes)?;
    set_limit(libc::RLIMIT_NPROC, spec.max_processes)?;
    Ok(())
}

fn set_limit(resource: libc::__rlimit_resource_t, value: u64) -> Result<()> {
    let limit = libc::rlimit {
        rlim_cur: value,
        rlim_max: value,
    };
    let result = unsafe { libc::setrlimit(resource, &limit) };
    if result != 0 {
        bail!(
            "set resource limit {resource}: {}",
            std::io::Error::last_os_error()
        );
    }
    Ok(())
}

fn apply_seccomp() -> Result<()> {
    #[cfg(not(target_arch = "x86_64"))]
    {
        bail!("the local seccomp policy currently supports x86_64 Linux only");
    }
    #[cfg(target_arch = "x86_64")]
    {
        const BPF_LD_W_ABS: u16 = 0x20;
        const BPF_JMP_JEQ_K: u16 = 0x15;
        const BPF_RET_K: u16 = 0x06;
        const SECCOMP_RET_ALLOW: u32 = 0x7fff0000;
        const SECCOMP_RET_ERRNO: u32 = 0x00050000;
        const ERRNO_EPERM: u32 = libc::EPERM as u32;
        let denied = [
            libc::SYS_bpf,
            libc::SYS_connect,
            libc::SYS_kexec_load,
            libc::SYS_keyctl,
            libc::SYS_mount,
            libc::SYS_open_by_handle_at,
            libc::SYS_perf_event_open,
            libc::SYS_ptrace,
            libc::SYS_reboot,
            libc::SYS_setns,
            libc::SYS_socket,
            libc::SYS_unshare,
        ];
        let mut filters = Vec::with_capacity(2 + denied.len() * 2);
        filters.push(libc::sock_filter {
            code: BPF_LD_W_ABS,
            jt: 0,
            jf: 0,
            k: 0,
        });
        for syscall in denied {
            filters.push(libc::sock_filter {
                code: BPF_JMP_JEQ_K,
                jt: 0,
                jf: 1,
                k: syscall as u32,
            });
            filters.push(libc::sock_filter {
                code: BPF_RET_K,
                jt: 0,
                jf: 0,
                k: SECCOMP_RET_ERRNO | ERRNO_EPERM,
            });
        }
        filters.push(libc::sock_filter {
            code: BPF_RET_K,
            jt: 0,
            jf: 0,
            k: SECCOMP_RET_ALLOW,
        });
        let program = libc::sock_fprog {
            len: filters.len().try_into()?,
            filter: filters.as_mut_ptr(),
        };
        let nnp = unsafe { libc::prctl(libc::PR_SET_NO_NEW_PRIVS, 1, 0, 0, 0) };
        if nnp != 0 {
            bail!("set no_new_privs: {}", std::io::Error::last_os_error());
        }
        let result = unsafe {
            libc::prctl(
                libc::PR_SET_SECCOMP,
                libc::SECCOMP_MODE_FILTER,
                &program as *const libc::sock_fprog,
            )
        };
        if result != 0 {
            bail!(
                "install seccomp policy: {}",
                std::io::Error::last_os_error()
            );
        }
        Ok(())
    }
}

fn cstr(path: impl AsRef<Path>) -> Result<CString> {
    Ok(CString::new(path.as_ref().as_os_str().as_encoded_bytes())?)
}

fn resolve_relative_paths(config: &mut LocalSandboxConfig, base_dir: &Path) {
    if config.workspace_dir.is_relative() {
        config.workspace_dir = base_dir.join(&config.workspace_dir);
    }
    if config.source_dir.is_relative() {
        config.source_dir = base_dir.join(&config.source_dir);
    }
}

fn validate_config(config: &LocalSandboxConfig) -> Result<()> {
    if !config.enabled {
        return Ok(());
    }
    if !config.source_dir.is_dir() {
        bail!(
            "sandbox.local.source_dir must be an existing directory: {}",
            config.source_dir.display()
        );
    }
    for (name, value) in [
        ("timeout_seconds", config.timeout_seconds),
        ("max_memory_bytes", config.max_memory_bytes),
        ("max_processes", config.max_processes),
    ] {
        if value == 0 {
            bail!("sandbox.local.{name} must be greater than zero");
        }
    }
    if config.max_output_bytes == 0 {
        bail!("sandbox.local.max_output_bytes must be greater than zero");
    }
    Ok(())
}

mod defaults {
    use std::path::PathBuf;

    pub(super) const fn enabled() -> bool {
        true
    }

    pub(super) fn workspace_dir() -> PathBuf {
        PathBuf::from(".milo/sandbox")
    }
    pub(super) fn source_dir() -> PathBuf {
        PathBuf::from(".")
    }
    pub(super) const fn timeout_seconds() -> u64 {
        10
    }
    pub(super) const fn max_output_bytes() -> usize {
        65_536
    }
    pub(super) const fn max_memory_bytes() -> u64 {
        256 * 1024 * 1024
    }
    pub(super) const fn max_processes() -> u64 {
        32
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::{
        os::unix::fs::PermissionsExt,
        sync::{Arc, Mutex as StdMutex},
    };
    use tokio::sync::oneshot;

    #[test]
    fn accepts_enabled_config_without_command_allowlist() {
        let config = LocalSandboxConfig {
            enabled: true,
            source_dir: PathBuf::from("."),
            ..default_local_config()
        };
        assert!(validate_config(&config).is_ok());
    }

    #[test]
    fn validates_host_provided_environment_variables() {
        let envs = HashMap::from([("API_TOKEN".to_owned(), "secret".to_owned())]);
        assert!(validate_envs(&envs).is_ok());

        let invalid_name = HashMap::from([("BAD=NAME".to_owned(), "value".to_owned())]);
        assert!(validate_envs(&invalid_name).is_err());

        let invalid_value = HashMap::from([("TOKEN".to_owned(), "bad\0value".to_owned())]);
        assert!(validate_envs(&invalid_value).is_err());
    }

    #[test]
    fn registry_builds_the_local_backend_and_rejects_duplicates() {
        let mut registry = SandboxBackendRegistry::with_local();
        assert_eq!(
            registry
                .build(crate::config::SandboxConfig::default())
                .unwrap()
                .name(),
            "local"
        );
        assert!(
            registry
                .register("local", |config| Ok(Arc::new(
                    LocalSandboxBackend::from_config(config)?
                )))
                .is_err()
        );
    }

    #[test]
    fn backend_resolves_paths_from_the_configuration_directory() {
        let base_dir = std::env::temp_dir().join(format!("milo-config-{}", Uuid::new_v4()));
        fs::create_dir_all(&base_dir).unwrap();
        let config = SandboxBackendConfig {
            raw: toml::toml! {
                enabled = false
                workspace_dir = "workspace"
                source_dir = "source"
            },
            base_dir: base_dir.clone(),
        };

        let sandbox = LocalSandboxBackend::from_config(config).unwrap();

        assert_eq!(sandbox.config.workspace_dir, base_dir.join("workspace"));
        assert_eq!(sandbox.config.source_dir, base_dir.join("source"));
        fs::remove_dir_all(base_dir).unwrap();
    }

    #[test]
    fn session_workspaces_are_stable_and_isolated_from_source() {
        let root = std::env::temp_dir().join(format!("milo-sandbox-{}", Uuid::new_v4()));
        let source = root.join("source");
        let workspaces = root.join("workspaces");
        fs::create_dir_all(&source).unwrap();
        fs::write(source.join("original.txt"), "source").unwrap();
        let backend = LocalSandboxBackend::new(LocalSandboxConfig {
            enabled: true,
            source_dir: source.clone(),
            workspace_dir: workspaces.clone(),
            ..default_local_config()
        });

        let first = backend.workspace_for("Http:alice:chat").unwrap();
        let repeated = backend.workspace_for("Http:alice:chat").unwrap();
        let other = backend.workspace_for("Http:bob:chat").unwrap();
        assert!(Arc::ptr_eq(&first, &repeated));
        assert_ne!(first.root, other.root);

        fs::write(first.upper.join("original.txt"), "changed only in overlay").unwrap();
        assert_eq!(
            fs::read_to_string(source.join("original.txt")).unwrap(),
            "source"
        );

        let first_root = first.root.clone();
        drop(first);
        drop(repeated);
        drop(other);
        drop(backend);
        assert!(
            !first_root.exists(),
            "backend shutdown removes session workspace"
        );
        let _ = fs::remove_dir_all(root);
    }

    #[tokio::test]
    async fn materializes_files_in_only_the_target_session_workspace() {
        let root = std::env::temp_dir().join(format!("milo-sandbox-files-{}", Uuid::new_v4()));
        let backend = LocalSandboxBackend::new(LocalSandboxConfig {
            enabled: true,
            source_dir: root.join("source"),
            workspace_dir: root.join("workspaces"),
            ..default_local_config()
        });
        let first = SandboxInvocationContext::new("Http:alice:first").unwrap();
        let other = SandboxInvocationContext::new("Http:alice:second").unwrap();
        backend
            .write_files(
                &first,
                HashMap::from([(
                    PathBuf::from(".milo/skills/demo/bin/run"),
                    SandboxFile {
                        content: b"#!/bin/sh\n".to_vec(),
                        executable: true,
                    },
                )]),
            )
            .await
            .unwrap();

        let first_workspace = backend.workspace_for(first.session_id()).unwrap();
        let other_workspace = backend.workspace_for(other.session_id()).unwrap();
        let file = first_workspace.upper.join(".milo/skills/demo/bin/run");
        assert_eq!(fs::read(&file).unwrap(), b"#!/bin/sh\n");
        assert_ne!(fs::metadata(file).unwrap().permissions().mode() & 0o111, 0);
        assert!(
            !other_workspace
                .upper
                .join(".milo/skills/demo/bin/run")
                .exists()
        );
        drop(first_workspace);
        drop(other_workspace);
        drop(backend);
        let _ = fs::remove_dir_all(root);
    }

    #[tokio::test]
    async fn commits_concurrent_runs_in_backend_start_order() {
        let commits = Arc::new(CommitQueue::new());
        let first = commits.reserve().await;
        let second = commits.reserve().await;
        let committed = Arc::new(StdMutex::new(Vec::new()));
        let committed_by_second = committed.clone();
        let commits_by_second = commits.clone();
        let (second_started, second_committed) = oneshot::channel();
        let second_task = tokio::spawn(async move {
            let _ = second_started.send(());
            commits_by_second
                .commit(second, || {
                    committed_by_second.lock().unwrap().push("second");
                    Ok(())
                })
                .await
        });
        second_committed.await.unwrap();
        assert!(
            !second_task.is_finished(),
            "the later run must wait for the earlier run to commit"
        );

        commits
            .commit(first, || {
                committed.lock().unwrap().push("first");
                Ok(())
            })
            .await
            .unwrap();
        second_task.await.unwrap().unwrap();
        assert_eq!(*committed.lock().unwrap(), ["first", "second"]);
    }

    #[tokio::test]
    async fn failed_run_advances_the_commit_queue_without_applying_changes() {
        let commits = Arc::new(CommitQueue::new());
        let failed = commits.reserve().await;
        let succeeding = commits.reserve().await;
        let committed = Arc::new(StdMutex::new(Vec::new()));
        let committed_by_success = committed.clone();
        let commits_by_success = commits.clone();
        let success_task = tokio::spawn(async move {
            commits_by_success
                .commit(succeeding, || {
                    committed_by_success.lock().unwrap().push("success");
                    Ok(())
                })
                .await
        });

        commits.commit(failed, || Ok(())).await.unwrap();
        success_task.await.unwrap().unwrap();
        assert_eq!(*committed.lock().unwrap(), ["success"]);
    }

    #[test]
    fn merge_overlay_delta_preserves_unrelated_session_changes() {
        let root = std::env::temp_dir().join(format!("milo-overlay-merge-{}", Uuid::new_v4()));
        let destination = root.join("session-upper");
        let delta = root.join("run-upper");
        fs::create_dir_all(destination.join("existing")).unwrap();
        fs::create_dir_all(delta.join("new")).unwrap();
        fs::write(destination.join("existing/keep.txt"), "keep").unwrap();
        fs::write(delta.join("new/created.txt"), "created").unwrap();

        merge_overlay_delta(&delta, &destination).unwrap();

        assert_eq!(
            fs::read_to_string(destination.join("existing/keep.txt")).unwrap(),
            "keep"
        );
        assert_eq!(
            fs::read_to_string(destination.join("new/created.txt")).unwrap(),
            "created"
        );
        let _ = fs::remove_dir_all(root);
    }

    #[test]
    fn overlay_snapshot_is_not_changed_by_later_session_writes() {
        let root = std::env::temp_dir().join(format!("milo-overlay-snapshot-{}", Uuid::new_v4()));
        let source = root.join("session-upper");
        let snapshot = root.join("run-lower");
        fs::create_dir_all(&source).unwrap();
        fs::create_dir_all(&snapshot).unwrap();
        fs::write(source.join("state.txt"), "before").unwrap();

        copy_overlay_layer(&source, &snapshot).unwrap();
        fs::write(source.join("state.txt"), "after").unwrap();

        assert_eq!(
            fs::read_to_string(snapshot.join("state.txt")).unwrap(),
            "before"
        );
        let _ = fs::remove_dir_all(root);
    }

    fn default_local_config() -> LocalSandboxConfig {
        LocalSandboxConfig {
            enabled: false,
            workspace_dir: defaults::workspace_dir(),
            source_dir: defaults::source_dir(),
            timeout_seconds: defaults::timeout_seconds(),
            max_output_bytes: defaults::max_output_bytes(),
            max_memory_bytes: defaults::max_memory_bytes(),
            max_processes: defaults::max_processes(),
        }
    }
}
