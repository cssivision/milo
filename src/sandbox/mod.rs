use std::{
    ffi::CString,
    fs,
    io::Read,
    os::unix::process::CommandExt,
    path::{Path, PathBuf},
    process::{Command as StdCommand, Stdio},
    time::Duration,
};

use anyhow::{Context, Result, bail};
use landlock::{
    ABI, Access, AccessFs, PathBeneath, PathFd, Ruleset, RulesetAttr, RulesetCreatedAttr,
    RulesetStatus,
};
use serde::{Deserialize, Serialize};
use tokio::{process::Command as TokioCommand, time::timeout};
use uuid::Uuid;

use crate::config::SandboxConfig;

const CHILD_SPEC_ENV: &str = "MILO_SANDBOX_CHILD_SPEC";

#[derive(Debug, Clone)]
pub struct Sandbox {
    config: SandboxConfig,
}

#[derive(Debug, Clone, Deserialize)]
pub struct SandboxRequest {
    pub program: String,
    #[serde(default)]
    pub args: Vec<String>,
}

#[derive(Debug, Clone, Serialize)]
pub struct SandboxOutput {
    pub status: Option<i32>,
    pub timed_out: bool,
    pub stdout: String,
    pub stderr: String,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
struct ChildSpec {
    program: String,
    args: Vec<String>,
    workspace: PathBuf,
    overlay_lower: PathBuf,
    overlay_upper: PathBuf,
    overlay_work: PathBuf,
    timeout_seconds: u64,
    max_output_bytes: usize,
    max_memory_bytes: u64,
    max_processes: u64,
}

impl Sandbox {
    pub fn new(config: SandboxConfig) -> Self {
        Self { config }
    }

    pub fn is_enabled(&self) -> bool {
        self.config.enabled
    }

    pub async fn execute(&self, request: SandboxRequest) -> Result<SandboxOutput> {
        if !self.config.enabled {
            bail!("sandbox is disabled");
        }
        self.validate_request(&request)?;

        let root = self
            .config
            .workspace_dir
            .join(format!("run-{}", Uuid::new_v4()));
        let upper = root.join("upper");
        let work = root.join("work");
        let workspace = root.join("workspace");
        fs::create_dir_all(&upper)?;
        fs::create_dir_all(&work)?;
        fs::create_dir_all(&workspace)?;

        let stdout_path = root.join("stdout");
        let stderr_path = root.join("stderr");
        let stdout = fs::File::create(&stdout_path)?;
        let stderr = fs::File::create(&stderr_path)?;
        let spec = ChildSpec {
            program: request.program,
            args: request.args,
            workspace,
            overlay_lower: self.config.source_dir.clone(),
            overlay_upper: upper,
            overlay_work: work,
            timeout_seconds: self.config.timeout_seconds,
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

        let mut child = command.spawn().context("start Linux sandbox")?;
        let timeout_duration = Duration::from_secs(self.config.timeout_seconds);
        let (status, timed_out) = match timeout(timeout_duration, child.wait()).await {
            Ok(status) => (status.context("wait for Linux sandbox")?, false),
            Err(_) => {
                child
                    .kill()
                    .await
                    .context("terminate sandbox after timeout")?;
                (child.wait().await.context("reap terminated sandbox")?, true)
            }
        };
        let output = SandboxOutput {
            status: status.code(),
            timed_out,
            stdout: read_limited(&stdout_path, self.config.max_output_bytes)?,
            stderr: read_limited(&stderr_path, self.config.max_output_bytes)?,
        };
        fs::remove_dir_all(root).context("remove sandbox workspace")?;
        Ok(output)
    }

    fn validate_request(&self, request: &SandboxRequest) -> Result<()> {
        let allowed =
            self.config.command.iter().any(|rule| {
                rule.program == request.program && args_match(&rule.args, &request.args)
            });
        if !allowed {
            bail!("sandbox command is not allowed: {}", request.program);
        }
        Ok(())
    }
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
    let error = StdCommand::new(&spec.program)
        .args(&spec.args)
        .env_clear()
        .exec();
    Err(error).context("exec sandboxed command")
}

fn args_match(patterns: &[String], args: &[String]) -> bool {
    patterns.len() == args.len()
        && patterns
            .iter()
            .zip(args)
            .all(|(pattern, arg)| pattern == "*" || pattern == arg)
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
    let data = format!(
        "lowerdir={},upperdir={},workdir={}",
        spec.overlay_lower.display(),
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

#[cfg(test)]
mod tests {
    use super::*;
    use crate::config::SandboxCommandConfig;

    #[test]
    fn command_arguments_require_an_exact_or_wildcard_match() {
        assert!(args_match(
            &["-c".into(), "*".into()],
            &["-c".into(), "print(1)".into()]
        ));
        assert!(!args_match(
            &["-c".into()],
            &["-c".into(), "print(1)".into()]
        ));
        assert!(!args_match(&["--version".into()], &["-c".into()]));
    }

    #[test]
    fn policy_rejects_programs_and_arguments_not_explicitly_allowed() {
        let sandbox = Sandbox::new(SandboxConfig {
            enabled: true,
            command: vec![
                SandboxCommandConfig {
                    program: "/usr/bin/python3".into(),
                    args: vec!["-c".into(), "*".into()],
                },
                SandboxCommandConfig {
                    program: "/usr/bin/python3".into(),
                    args: vec!["--version".into()],
                },
            ],
            ..SandboxConfig::default()
        });

        assert!(
            sandbox
                .validate_request(&SandboxRequest {
                    program: "/usr/bin/python3".into(),
                    args: vec!["-c".into(), "print(1)".into()],
                })
                .is_ok()
        );
        assert!(
            sandbox
                .validate_request(&SandboxRequest {
                    program: "/usr/bin/python3".into(),
                    args: vec!["--version".into()],
                })
                .is_ok()
        );
        assert!(
            sandbox
                .validate_request(&SandboxRequest {
                    program: "/usr/bin/env".into(),
                    args: vec![],
                })
                .is_err()
        );
        assert!(
            sandbox
                .validate_request(&SandboxRequest {
                    program: "/usr/bin/python3".into(),
                    args: vec!["--help".into()],
                })
                .is_err()
        );
    }
}
