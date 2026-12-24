use std::collections::HashMap;
use std::fs::{self, OpenOptions};
use std::io;
use std::os::unix::ffi::OsStrExt;
use std::os::unix::process::ExitStatusExt;
use std::path::{Path, PathBuf};
use std::process::{Child, Command, ExitStatus, Stdio};
use std::sync::{Mutex, MutexGuard};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use anyhow::{bail, Context, Result};
use serde::{Deserialize, Serialize};

use crate::config::CgroupDriverConfig;
use crate::oci::spec::Spec;
use crate::proto::runtime::v1::LinuxContainerResources;

use super::{
    ContainerConfig, ContainerStatus, MountSemanticsError, RuntimeBackend, RuntimeContextKind,
    RuntimeContextManager, RuntimeFeatureProbe, TaskController,
};

const DEFAULT_CMDLINE: &str = "console=hvc0";
const DEFAULT_VCPUS: u8 = 2;
const DEFAULT_MEMORY_MB: u64 = 1024;
const DEFAULT_STATE_DIR_NAME: &str = "cloud-hypervisor";
const DEFAULT_LOG_FILE_NAME: &str = "cloud-hypervisor.log";
const STARTUP_GRACE_PERIOD: Duration = Duration::from_millis(10);
const KILL_WAIT_TIMEOUT: Duration = Duration::from_secs(2);
const PROCESS_POLL_INTERVAL: Duration = Duration::from_millis(20);

const CRIO_CONTAINER_TYPE_ANNOTATION: &str = "io.kubernetes.cri-o.ContainerType";
const CRIO_SANDBOX_ID_ANNOTATION: &str = "io.kubernetes.cri-o.SandboxID";
const CONTAINERD_CONTAINER_TYPE_ANNOTATION: &str = "io.kubernetes.cri.container-type";
const CONTAINERD_SANDBOX_ID_ANNOTATION: &str = "io.kubernetes.cri.sandbox-id";
const CONTAINER_TYPE_SANDBOX: &str = "sandbox";

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CloudHypervisorBackendOptions {
    pub kernel: PathBuf,
    pub initramfs: Option<PathBuf>,
    pub cmdline: String,
    pub disk: Option<String>,
    pub default_vcpus: u8,
    pub default_memory_mb: u64,
    pub state_dir: Option<PathBuf>,
    pub log_file: Option<PathBuf>,
}

impl Default for CloudHypervisorBackendOptions {
    fn default() -> Self {
        Self {
            kernel: PathBuf::new(),
            initramfs: None,
            cmdline: DEFAULT_CMDLINE.to_string(),
            disk: None,
            default_vcpus: DEFAULT_VCPUS,
            default_memory_mb: DEFAULT_MEMORY_MB,
            state_dir: None,
            log_file: None,
        }
    }
}

impl CloudHypervisorBackendOptions {
    pub fn from_backend_options(options: &HashMap<String, String>) -> Result<Self> {
        let mut resolved = Self::default();
        for (key, value) in options {
            match key.as_str() {
                "kernel" => {
                    resolved.kernel = PathBuf::from(non_empty_option("kernel", value)?);
                }
                "initramfs" => {
                    resolved.initramfs = Some(PathBuf::from(non_empty_option("initramfs", value)?));
                }
                "cmdline" => {
                    resolved.cmdline = non_empty_option("cmdline", value)?;
                }
                "disk" => {
                    resolved.disk = Some(non_empty_option("disk", value)?);
                }
                "default_vcpus" => {
                    resolved.default_vcpus = parse_positive_option("default_vcpus", value)?;
                }
                "default_memory_mb" => {
                    resolved.default_memory_mb = parse_positive_option("default_memory_mb", value)?;
                }
                "state_dir" => {
                    resolved.state_dir = Some(PathBuf::from(non_empty_option("state_dir", value)?));
                }
                "log_file" => {
                    resolved.log_file = Some(PathBuf::from(non_empty_option("log_file", value)?));
                }
                other => bail!("unsupported cloud-hypervisor backend option {other}"),
            }
        }
        if resolved.kernel.as_os_str().is_empty() {
            bail!("cloud-hypervisor backend option kernel is required");
        }
        Ok(resolved)
    }
}

#[derive(Debug)]
pub struct CloudHypervisorBackend {
    runtime_root: PathBuf,
    runtime_path: PathBuf,
    runtime_config_path: PathBuf,
    options: CloudHypervisorBackendOptions,
    tasks: Mutex<HashMap<String, Child>>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
struct CloudHypervisorTaskState {
    id: String,
    sandbox_id: String,
    kernel: PathBuf,
    state_dir: PathBuf,
    state_file: PathBuf,
    api_socket: PathBuf,
    status: CloudHypervisorTaskStatus,
    pid: Option<u32>,
    exit_code: Option<i32>,
    created_at_unix_ms: u64,
    started_at_unix_ms: Option<u64>,
    stopped_at_unix_ms: Option<u64>,
}

#[derive(Debug, Clone, Copy, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "lowercase")]
enum CloudHypervisorTaskStatus {
    Created,
    Running,
    Stopped,
}

enum ProcessObservation {
    Running,
    Exited(Option<i32>),
}

impl CloudHypervisorBackend {
    pub fn new(
        runtime_path: impl Into<PathBuf>,
        runtime_root: impl Into<PathBuf>,
        runtime_config_path: impl Into<PathBuf>,
        options: CloudHypervisorBackendOptions,
    ) -> Self {
        Self {
            runtime_root: runtime_root.into(),
            runtime_path: runtime_path.into(),
            runtime_config_path: runtime_config_path.into(),
            options,
            tasks: Mutex::new(HashMap::new()),
        }
    }

    pub fn options(&self) -> &CloudHypervisorBackendOptions {
        &self.options
    }

    fn state_root(&self) -> PathBuf {
        self.options
            .state_dir
            .clone()
            .unwrap_or_else(|| self.runtime_root.join(DEFAULT_STATE_DIR_NAME))
    }

    fn task_dir(&self, container_id: &str) -> PathBuf {
        self.state_root().join(container_id)
    }

    fn state_path(&self, container_id: &str) -> PathBuf {
        self.task_dir(container_id).join("state.json")
    }

    fn lock_tasks(&self) -> Result<MutexGuard<'_, HashMap<String, Child>>> {
        self.tasks
            .lock()
            .map_err(|_| anyhow::anyhow!("cloud-hypervisor task map lock poisoned"))
    }

    fn read_state(&self, container_id: &str) -> Result<Option<CloudHypervisorTaskState>> {
        let path = self.state_path(container_id);
        if !path.exists() {
            return Ok(None);
        }
        let data = fs::read(&path).with_context(|| {
            format!(
                "failed to read cloud-hypervisor task state {}",
                path.display()
            )
        })?;
        let state = serde_json::from_slice(&data).with_context(|| {
            format!(
                "failed to parse cloud-hypervisor task state {}",
                path.display()
            )
        })?;
        Ok(Some(state))
    }

    fn write_state(&self, state: &CloudHypervisorTaskState) -> Result<()> {
        fs::create_dir_all(&state.state_dir).with_context(|| {
            format!(
                "failed to create cloud-hypervisor task directory {}",
                state.state_dir.display()
            )
        })?;
        let data = serde_json::to_vec_pretty(state)
            .context("failed to encode cloud-hypervisor task state")?;
        let temp_file = state.state_file.with_extension("json.tmp");
        fs::write(&temp_file, data).with_context(|| {
            format!(
                "failed to write cloud-hypervisor task state {}",
                temp_file.display()
            )
        })?;
        fs::rename(&temp_file, &state.state_file).with_context(|| {
            format!(
                "failed to replace cloud-hypervisor task state {}",
                state.state_file.display()
            )
        })?;
        Ok(())
    }

    fn unsupported_context(operation: &str) -> anyhow::Error {
        anyhow::anyhow!(
            "cloud-hypervisor backend does not support OCI context operation {operation}"
        )
    }

    fn unsupported_task(operation: &str) -> anyhow::Error {
        anyhow::anyhow!("cloud-hypervisor backend does not support task operation {operation}")
    }

    fn unsupported_workload() -> anyhow::Error {
        anyhow::anyhow!("cloud-hypervisor backend currently supports pod sandbox VM only")
    }

    fn is_sandbox_container(container_id: &str, config: &ContainerConfig) -> bool {
        container_id.starts_with("pause-")
            || config.annotations.iter().any(|(key, value)| {
                matches!(
                    key.as_str(),
                    CRIO_CONTAINER_TYPE_ANNOTATION | CONTAINERD_CONTAINER_TYPE_ANNOTATION
                ) && value.trim() == CONTAINER_TYPE_SANDBOX
            })
    }

    fn sandbox_id(container_id: &str, config: &ContainerConfig) -> String {
        config
            .annotations
            .iter()
            .find(|(key, value)| {
                matches!(
                    key.as_str(),
                    CRIO_SANDBOX_ID_ANNOTATION | CONTAINERD_SANDBOX_ID_ANNOTATION
                ) && !value.trim().is_empty()
            })
            .map(|(_, value)| value.trim().to_string())
            .unwrap_or_else(|| {
                container_id
                    .strip_prefix("pause-")
                    .unwrap_or(container_id)
                    .to_string()
            })
    }

    fn hypervisor_command(&self, state: &CloudHypervisorTaskState) -> Command {
        let mut command = Command::new(&self.runtime_path);
        command
            .arg("--api-socket")
            .arg(format!("path={}", state.api_socket.display()))
            .arg("--kernel")
            .arg(&state.kernel);
        if let Some(initramfs) = self.options.initramfs.as_ref() {
            command.arg("--initramfs").arg(initramfs);
        }
        if let Some(disk) = self.options.disk.as_ref() {
            command.arg("--disk").arg(disk);
        }
        command
            .arg("--cmdline")
            .arg(&self.options.cmdline)
            .arg("--cpus")
            .arg(format!("boot={}", self.options.default_vcpus))
            .arg("--memory")
            .arg(format!("size={}M", self.options.default_memory_mb))
            .arg("--serial")
            .arg("tty")
            .arg("--console")
            .arg("off");
        command
    }

    fn spawn_hypervisor(&self, state: &CloudHypervisorTaskState) -> Result<Child> {
        let mut command = self.hypervisor_command(state);
        command.stdin(Stdio::null());
        let log_file = self
            .options
            .log_file
            .clone()
            .unwrap_or_else(|| state.state_dir.join(DEFAULT_LOG_FILE_NAME));
        if let Some(parent) = log_file
            .parent()
            .filter(|path| !path.as_os_str().is_empty())
        {
            fs::create_dir_all(parent).with_context(|| {
                format!(
                    "failed to create cloud-hypervisor log directory {}",
                    parent.display()
                )
            })?;
        }
        let stdout = OpenOptions::new()
            .create(true)
            .append(true)
            .open(&log_file)
            .with_context(|| {
                format!(
                    "failed to open cloud-hypervisor log file {}",
                    log_file.display()
                )
            })?;
        let stderr = stdout.try_clone().with_context(|| {
            format!(
                "failed to clone cloud-hypervisor log file {}",
                log_file.display()
            )
        })?;
        command
            .stdout(Stdio::from(stdout))
            .stderr(Stdio::from(stderr));
        command.spawn().with_context(|| {
            format!(
                "failed to start cloud-hypervisor {} for task {}",
                self.runtime_path.display(),
                state.id
            )
        })
    }

    fn process_matches(state: &CloudHypervisorTaskState, pid: u32) -> Result<bool> {
        let path = PathBuf::from(format!("/proc/{pid}/cmdline"));
        let cmdline = match fs::read(&path) {
            Ok(cmdline) => cmdline,
            Err(err) if err.kind() == io::ErrorKind::NotFound => return Ok(false),
            Err(err) => {
                return Err(err).with_context(|| {
                    format!("failed to inspect cloud-hypervisor pid {pid} identity")
                })
            }
        };
        Ok(Self::cmdline_matches_api_socket(
            &cmdline,
            &state.api_socket,
        ))
    }

    fn cmdline_matches_api_socket(cmdline: &[u8], api_socket: &Path) -> bool {
        let mut args = cmdline.split(|byte| *byte == 0);
        while let Some(arg) = args.next() {
            if arg == b"--api-socket" {
                let value = args.next().unwrap_or_default();
                let api_socket = api_socket.as_os_str().as_bytes();
                if value == api_socket || value.strip_prefix(b"path=") == Some(api_socket) {
                    return true;
                }
            }
        }
        false
    }

    fn exit_status_code(status: ExitStatus) -> i32 {
        status
            .code()
            .unwrap_or_else(|| status.signal().map(|signal| 128 + signal).unwrap_or(-1))
    }

    fn inspect_process(
        &self,
        state: &CloudHypervisorTaskState,
        pid: u32,
    ) -> Result<ProcessObservation> {
        let mut tasks = self.lock_tasks()?;
        if let Some(child) = tasks.get_mut(&state.id) {
            if let Some(status) = child
                .try_wait()
                .with_context(|| format!("failed to inspect cloud-hypervisor task {}", state.id))?
            {
                return Ok(ProcessObservation::Exited(Some(Self::exit_status_code(
                    status,
                ))));
            }
        }
        drop(tasks);

        if Self::process_matches(state, pid)? {
            Ok(ProcessObservation::Running)
        } else {
            Ok(ProcessObservation::Exited(None))
        }
    }

    fn mark_stopped_locked(
        &self,
        state: &mut CloudHypervisorTaskState,
        exit_code: Option<i32>,
        tasks: &mut HashMap<String, Child>,
    ) -> Result<()> {
        state.status = CloudHypervisorTaskStatus::Stopped;
        state.exit_code = Some(exit_code.unwrap_or(-1));
        state.pid = None;
        state.stopped_at_unix_ms = Some(now_unix_ms());
        if let Some(child) = tasks.get_mut(&state.id) {
            let _ = child.kill();
            let _ = child.wait();
        }
        tasks.remove(&state.id);
        self.write_state(state)
    }

    fn mark_stopped(
        &self,
        state: &mut CloudHypervisorTaskState,
        exit_code: Option<i32>,
    ) -> Result<()> {
        let mut tasks = self.lock_tasks()?;
        self.mark_stopped_locked(state, exit_code, &mut tasks)
    }

    fn reconcile_running_state(
        &self,
        mut state: CloudHypervisorTaskState,
    ) -> Result<CloudHypervisorTaskState> {
        if state.status != CloudHypervisorTaskStatus::Running {
            return Ok(state);
        }
        let Some(pid) = state.pid else {
            self.mark_stopped(&mut state, None)?;
            return Ok(state);
        };
        match self.inspect_process(&state, pid)? {
            ProcessObservation::Running => Ok(state),
            ProcessObservation::Exited(exit_code) => {
                self.mark_stopped(&mut state, exit_code)?;
                Ok(state)
            }
        }
    }

    fn signal_if_matches(
        state: &CloudHypervisorTaskState,
        pid: u32,
        signal: nix::sys::signal::Signal,
    ) -> Result<bool> {
        if !Self::process_matches(state, pid)? {
            return Ok(false);
        }
        match nix::sys::signal::kill(nix::unistd::Pid::from_raw(pid as i32), signal) {
            Ok(()) => Ok(true),
            Err(nix::errno::Errno::ESRCH) => Ok(false),
            Err(err) => Err(err).with_context(|| {
                format!("failed to send {signal:?} to cloud-hypervisor pid {pid}")
            }),
        }
    }

    fn wait_for_exit(
        &self,
        state: &CloudHypervisorTaskState,
        pid: u32,
        timeout: Duration,
    ) -> Result<Option<i32>> {
        let deadline = Instant::now() + timeout;
        loop {
            match self.inspect_process(state, pid)? {
                ProcessObservation::Exited(exit_code) => return Ok(Some(exit_code.unwrap_or(-1))),
                ProcessObservation::Running => {}
            }
            if Instant::now() >= deadline {
                return Ok(None);
            }
            std::thread::sleep(PROCESS_POLL_INTERVAL);
        }
    }
}

impl TaskController for CloudHypervisorBackend {
    fn create_container(&self, container_id: &str, config: &ContainerConfig) -> Result<String> {
        if !Self::is_sandbox_container(container_id, config) {
            return Err(Self::unsupported_workload());
        }
        if self.options.kernel.as_os_str().is_empty() {
            bail!("cloud-hypervisor backend option kernel is required");
        }
        if self.read_state(container_id)?.is_some() {
            bail!("cloud-hypervisor task {container_id} already exists");
        }

        let state_dir = self.task_dir(container_id);
        let state = CloudHypervisorTaskState {
            id: container_id.to_string(),
            sandbox_id: Self::sandbox_id(container_id, config),
            kernel: self.options.kernel.clone(),
            state_file: state_dir.join("state.json"),
            api_socket: state_dir.join("api.sock"),
            state_dir,
            status: CloudHypervisorTaskStatus::Created,
            pid: None,
            exit_code: None,
            created_at_unix_ms: now_unix_ms(),
            started_at_unix_ms: None,
            stopped_at_unix_ms: None,
        };
        self.write_state(&state)?;
        Ok(state.state_dir.to_string_lossy().into_owned())
    }

    fn start_container(&self, container_id: &str) -> Result<()> {
        let state = self.read_state(container_id)?.ok_or_else(|| {
            anyhow::anyhow!("cloud-hypervisor task {container_id} does not exist")
        })?;
        let state = self.reconcile_running_state(state)?;
        match state.status {
            CloudHypervisorTaskStatus::Running => return Ok(()),
            CloudHypervisorTaskStatus::Stopped => {
                bail!("cloud-hypervisor task {container_id} is stopped and cannot be restarted")
            }
            CloudHypervisorTaskStatus::Created => {}
        }

        let mut tasks = self.lock_tasks()?;
        let mut state = self.read_state(container_id)?.ok_or_else(|| {
            anyhow::anyhow!("cloud-hypervisor task {container_id} does not exist")
        })?;
        match state.status {
            CloudHypervisorTaskStatus::Running => return Ok(()),
            CloudHypervisorTaskStatus::Stopped => {
                bail!("cloud-hypervisor task {container_id} is stopped and cannot be restarted")
            }
            CloudHypervisorTaskStatus::Created => {}
        }
        if tasks.contains_key(container_id) {
            bail!("cloud-hypervisor task {container_id} already has a spawned process");
        }
        let child = self.spawn_hypervisor(&state)?;
        let pid = child.id();
        tasks.insert(container_id.to_string(), child);

        state.status = CloudHypervisorTaskStatus::Running;
        state.pid = Some(pid);
        state.exit_code = None;
        state.started_at_unix_ms = Some(now_unix_ms());
        state.stopped_at_unix_ms = None;
        if let Err(err) = self.write_state(&state) {
            if let Some(child) = tasks.get_mut(container_id) {
                let _ = child.kill();
                let _ = child.wait();
            }
            tasks.remove(container_id);
            return Err(err);
        }
        drop(tasks);

        std::thread::sleep(STARTUP_GRACE_PERIOD);

        let mut tasks = self.lock_tasks()?;
        let Some(child) = tasks.get_mut(container_id) else {
            // A concurrent stop/remove has already reaped the starting process.
            return Ok(());
        };
        let startup_status = child.try_wait().with_context(|| {
            format!("failed to inspect cloud-hypervisor task {container_id} after start")
        });
        match startup_status {
            Ok(Some(status)) => {
                self.mark_stopped_locked(
                    &mut state,
                    Some(Self::exit_status_code(status)),
                    &mut tasks,
                )?;
                bail!(
                    "cloud-hypervisor process for task {container_id} exited during startup: {status}"
                );
            }
            Ok(None) => Ok(()),
            Err(err) => {
                self.mark_stopped_locked(&mut state, None, &mut tasks)?;
                Err(err)
            }
        }
    }

    fn stop_container(&self, container_id: &str, timeout: Option<u32>) -> Result<()> {
        let state = self.read_state(container_id)?.ok_or_else(|| {
            anyhow::anyhow!("cloud-hypervisor task {container_id} does not exist")
        })?;
        let mut state = self.reconcile_running_state(state)?;
        if state.status == CloudHypervisorTaskStatus::Stopped {
            return Ok(());
        }

        let mut exit_code = None;
        if let Some(pid) = state.pid {
            if Self::signal_if_matches(&state, pid, nix::sys::signal::Signal::SIGTERM)? {
                let graceful_timeout = Duration::from_secs(timeout.unwrap_or(10).into());
                exit_code = self.wait_for_exit(&state, pid, graceful_timeout)?;
                if exit_code.is_none()
                    && Self::signal_if_matches(&state, pid, nix::sys::signal::Signal::SIGKILL)?
                {
                    exit_code = self.wait_for_exit(&state, pid, KILL_WAIT_TIMEOUT)?;
                    if exit_code.is_none() {
                        bail!("cloud-hypervisor task {container_id} did not stop after SIGKILL");
                    }
                }
            }
        }
        self.mark_stopped(&mut state, exit_code)
    }

    fn remove_container(&self, container_id: &str) -> Result<()> {
        if self.read_state(container_id)?.is_some() {
            self.stop_container(container_id, None)?;
            if matches!(
                self.container_status(container_id)?,
                ContainerStatus::Running
            ) {
                bail!("cloud-hypervisor task {container_id} is still running");
            }
        }
        let task_dir = self.task_dir(container_id);
        if task_dir.exists() {
            fs::remove_dir_all(&task_dir).with_context(|| {
                format!(
                    "failed to remove cloud-hypervisor task directory {}",
                    task_dir.display()
                )
            })?;
        }
        Ok(())
    }

    fn container_status(&self, container_id: &str) -> Result<ContainerStatus> {
        let Some(state) = self.read_state(container_id)? else {
            return Ok(ContainerStatus::Unknown);
        };
        let state = self.reconcile_running_state(state)?;
        Ok(match state.status {
            CloudHypervisorTaskStatus::Created => ContainerStatus::Created,
            CloudHypervisorTaskStatus::Running => ContainerStatus::Running,
            CloudHypervisorTaskStatus::Stopped => {
                ContainerStatus::Stopped(state.exit_code.unwrap_or(-1))
            }
        })
    }

    fn reopen_container_log(&self, _container_id: &str) -> Result<()> {
        Err(Self::unsupported_task("reopen_container_log"))
    }

    fn exec_in_container(
        &self,
        _container_id: &str,
        _command: &[String],
        _tty: bool,
    ) -> Result<i32> {
        Err(Self::unsupported_task("exec_in_container"))
    }

    fn update_container_resources(
        &self,
        _container_id: &str,
        _resources: &LinuxContainerResources,
    ) -> Result<()> {
        Err(Self::unsupported_task("update_container_resources"))
    }

    fn is_container_paused(&self, _container_id: &str) -> Result<bool> {
        Ok(false)
    }

    fn restore_attach_shim(&self, _container_id: &str) -> Result<()> {
        Err(Self::unsupported_task("restore_attach_shim"))
    }

    fn open_attach_stream(
        &self,
        _container_id: &str,
        _stdin: bool,
        _stdout: bool,
        _stderr: bool,
        _tty: bool,
    ) -> Result<crate::shim_rpc::OpenAttachStreamResponse> {
        Err(Self::unsupported_task("open_attach_stream"))
    }

    fn close_attach_stream(&self, _container_id: &str, _stream_id: &str) -> Result<()> {
        Err(Self::unsupported_task("close_attach_stream"))
    }

    fn resize_attach_pty(
        &self,
        _container_id: &str,
        _stream_id: Option<&str>,
        _width: u16,
        _height: u16,
    ) -> Result<()> {
        Err(Self::unsupported_task("resize_attach_pty"))
    }

    fn shim_status(&self, _container_id: &str) -> Result<Option<crate::shim_rpc::StatusResponse>> {
        Ok(None)
    }

    fn restore_container_from_checkpoint(
        &self,
        _container_id: &str,
        _checkpoint_path: &Path,
        _work_path: &Path,
    ) -> Result<()> {
        Err(Self::unsupported_task("restore_container_from_checkpoint"))
    }

    fn pause_container(&self, _container_id: &str) -> Result<()> {
        Err(Self::unsupported_task("pause_container"))
    }

    fn checkpoint_container(
        &self,
        _container_id: &str,
        _location: &Path,
        _work_path: &Path,
    ) -> Result<()> {
        Err(Self::unsupported_task("checkpoint_container"))
    }

    fn resume_container(&self, _container_id: &str) -> Result<()> {
        Err(Self::unsupported_task("resume_container"))
    }

    fn container_pid(&self, container_id: &str) -> Result<Option<i32>> {
        let Some(state) = self.read_state(container_id)? else {
            return Ok(None);
        };
        let state = self.reconcile_running_state(state)?;
        Ok(state
            .pid
            .filter(|_| state.status == CloudHypervisorTaskStatus::Running)
            .map(|pid| pid as i32))
    }
}

impl RuntimeContextManager for CloudHypervisorBackend {
    fn bundle_path_for(&self, container_id: &str) -> PathBuf {
        self.task_dir(container_id)
    }

    fn enforce_oom_score_adj_policy(&self, _spec: &mut Spec) -> Result<()> {
        Err(Self::unsupported_context("enforce_oom_score_adj_policy"))
    }

    fn prepare_rootfs(
        &self,
        _container_id: &str,
        _config: &ContainerConfig,
    ) -> Result<super::PreparedRootfsMount> {
        Err(Self::unsupported_context("prepare_rootfs"))
    }

    fn build_spec(&self, _container_id: &str, _config: &ContainerConfig) -> Result<Spec> {
        Err(Self::unsupported_context("build_spec"))
    }

    fn write_bundle(&self, _container_id: &str, _rootfs: &Path, _spec: &Spec) -> Result<()> {
        Err(Self::unsupported_context("write_bundle"))
    }

    fn create_task_from_prepared_bundle(
        &self,
        _container_id: &str,
        _rootfs: super::PreparedRootfsMount,
    ) -> Result<()> {
        Err(Self::unsupported_context(
            "create_task_from_prepared_bundle",
        ))
    }

    fn load_spec(&self, _container_id: &str) -> Result<Spec> {
        Err(Self::unsupported_context("load_spec"))
    }

    fn validate_mount_requests(
        &self,
        _config: &ContainerConfig,
    ) -> std::result::Result<(), MountSemanticsError> {
        Err(MountSemanticsError::MissingSource {
            source_path: PathBuf::from("/cloud-hypervisor/unsupported"),
            destination: PathBuf::from("/cloud-hypervisor/unsupported"),
        })
    }
}

impl RuntimeBackend for CloudHypervisorBackend {
    fn backend_name(&self) -> &str {
        "cloud-hypervisor"
    }

    fn context_kind(&self) -> RuntimeContextKind {
        RuntimeContextKind::DirectTask
    }

    fn runtime_root(&self) -> &Path {
        &self.runtime_root
    }

    fn runtime_path(&self) -> &Path {
        &self.runtime_path
    }

    fn runtime_config_path(&self) -> &Path {
        &self.runtime_config_path
    }

    fn task_controller(&self) -> &dyn TaskController {
        self
    }

    fn runtime_context(&self) -> &dyn RuntimeContextManager {
        self
    }

    fn probe_runtime_features(&self) -> RuntimeFeatureProbe {
        let mut probe = RuntimeFeatureProbe::default();
        match Command::new(&self.runtime_path).arg("--version").output() {
            Ok(output) if output.status.success() => {
                probe.available = true;
            }
            Ok(output) => {
                let stderr = String::from_utf8_lossy(output.stderr.as_slice())
                    .trim()
                    .to_string();
                probe.error = Some(if stderr.is_empty() {
                    format!("cloud-hypervisor --version failed with {}", output.status)
                } else {
                    format!("cloud-hypervisor --version failed: {stderr}")
                });
            }
            Err(err) => {
                probe.error = Some(format!(
                    "failed to execute cloud-hypervisor {}: {err}",
                    self.runtime_path.display()
                ));
            }
        }
        probe
    }

    fn cgroup_driver(&self) -> CgroupDriverConfig {
        CgroupDriverConfig::Cgroupfs
    }
}

fn non_empty_option(name: &str, value: &str) -> Result<String> {
    let trimmed = value.trim();
    if trimmed.is_empty() {
        bail!("cloud-hypervisor backend option {name} must not be empty");
    }
    Ok(trimmed.to_string())
}

fn parse_positive_option<T>(name: &str, value: &str) -> Result<T>
where
    T: std::str::FromStr + PartialOrd + From<u8>,
{
    let parsed = value.trim().parse::<T>().map_err(|_| {
        anyhow::anyhow!("cloud-hypervisor backend option {name} has invalid numeric value {value}")
    })?;
    if parsed <= T::from(0) {
        bail!("cloud-hypervisor backend option {name} must be greater than zero");
    }
    Ok(parsed)
}

fn now_unix_ms() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default()
        .as_millis()
        .try_into()
        .unwrap_or(u64::MAX)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn minimal_options() -> HashMap<String, String> {
        HashMap::from([("kernel".to_string(), "/boot/vmlinux".to_string())])
    }

    #[test]
    fn cloud_hypervisor_pid_identity_requires_exact_api_socket_argument() {
        let api_socket = Path::new("/run/crius/task/api.sock");
        assert!(CloudHypervisorBackend::cmdline_matches_api_socket(
            b"cloud-hypervisor\0--api-socket\0path=/run/crius/task/api.sock\0--kernel\0/vmlinux\0",
            api_socket,
        ));
        assert!(CloudHypervisorBackend::cmdline_matches_api_socket(
            b"cloud-hypervisor\0--api-socket\0/run/crius/task/api.sock\0--kernel\0/vmlinux\0",
            api_socket,
        ));
        assert!(!CloudHypervisorBackend::cmdline_matches_api_socket(
            b"cloud-hypervisor\0--api-socket\0path=/run/crius/task/api.sock.extra\0",
            api_socket,
        ));
        assert!(!CloudHypervisorBackend::cmdline_matches_api_socket(
            b"cloud-hypervisor\0--api-socket\0/run/crius/task/api.sock.extra\0",
            api_socket,
        ));
        assert!(!CloudHypervisorBackend::cmdline_matches_api_socket(
            b"cloud-hypervisor\0--kernel\0/run/crius/task/api.sock\0",
            api_socket,
        ));
        assert!(!CloudHypervisorBackend::cmdline_matches_api_socket(
            b"cloud-hypervisor\0--api-socket=/run/crius/task/api.sock\0",
            api_socket,
        ));
        assert!(!CloudHypervisorBackend::cmdline_matches_api_socket(
            b"cloud-hypervisor\0/run/crius/task\0",
            api_socket,
        ));
    }

    #[test]
    fn cloud_hypervisor_options_have_expected_defaults() {
        let options = CloudHypervisorBackendOptions::default();

        assert!(options.kernel.as_os_str().is_empty());
        assert_eq!(options.initramfs, None);
        assert_eq!(options.cmdline, "console=hvc0");
        assert_eq!(options.disk, None);
        assert_eq!(options.default_vcpus, 2);
        assert_eq!(options.default_memory_mb, 1024);
        assert_eq!(options.state_dir, None);
        assert_eq!(options.log_file, None);

        let parsed = CloudHypervisorBackendOptions::from_backend_options(&minimal_options())
            .expect("minimal options should parse");
        assert_eq!(parsed.kernel, PathBuf::from("/boot/vmlinux"));
        assert_eq!(parsed.cmdline, options.cmdline);
        assert_eq!(parsed.default_vcpus, options.default_vcpus);
        assert_eq!(parsed.default_memory_mb, options.default_memory_mb);
    }

    #[test]
    fn cloud_hypervisor_options_parse_all_supported_values() {
        let options = HashMap::from([
            ("kernel".to_string(), "/boot/vmlinux".to_string()),
            ("initramfs".to_string(), "/boot/initrd.img".to_string()),
            ("cmdline".to_string(), "console=hvc0 quiet".to_string()),
            (
                "disk".to_string(),
                "path=/images/root.img,readonly=on".to_string(),
            ),
            ("default_vcpus".to_string(), "4".to_string()),
            ("default_memory_mb".to_string(), "2048".to_string()),
            ("state_dir".to_string(), "/run/crius/vms".to_string()),
            (
                "log_file".to_string(),
                "/var/log/crius/microvm.log".to_string(),
            ),
        ]);

        let parsed = CloudHypervisorBackendOptions::from_backend_options(&options)
            .expect("supported options should parse");
        assert_eq!(parsed.initramfs, Some(PathBuf::from("/boot/initrd.img")));
        assert_eq!(parsed.cmdline, "console=hvc0 quiet");
        assert_eq!(
            parsed.disk.as_deref(),
            Some("path=/images/root.img,readonly=on")
        );
        assert_eq!(parsed.default_vcpus, 4);
        assert_eq!(parsed.default_memory_mb, 2048);
        assert_eq!(parsed.state_dir, Some(PathBuf::from("/run/crius/vms")));
        assert_eq!(
            parsed.log_file,
            Some(PathBuf::from("/var/log/crius/microvm.log"))
        );
    }

    #[test]
    fn cloud_hypervisor_options_reject_missing_empty_and_unknown_values() {
        let err = CloudHypervisorBackendOptions::from_backend_options(&HashMap::new())
            .expect_err("kernel is required");
        assert!(err.to_string().contains("kernel is required"));

        let err = CloudHypervisorBackendOptions::from_backend_options(&HashMap::from([(
            "kernel".to_string(),
            "  ".to_string(),
        )]))
        .expect_err("empty kernel must fail");
        assert!(err.to_string().contains("kernel must not be empty"));

        let mut options = minimal_options();
        options.insert("sandbox_type".to_string(), "vm".to_string());
        let err = CloudHypervisorBackendOptions::from_backend_options(&options)
            .expect_err("unknown option must fail");
        assert!(err
            .to_string()
            .contains("unsupported cloud-hypervisor backend option sandbox_type"));
    }

    #[test]
    fn cloud_hypervisor_options_reject_invalid_numbers() {
        for value in ["0", "-1", "not-a-number", "256"] {
            let mut options = minimal_options();
            options.insert("default_vcpus".to_string(), value.to_string());
            assert!(
                CloudHypervisorBackendOptions::from_backend_options(&options).is_err(),
                "default_vcpus={value} must fail"
            );
        }
        for value in ["0", "-1", "not-a-number"] {
            let mut options = minimal_options();
            options.insert("default_memory_mb".to_string(), value.to_string());
            assert!(
                CloudHypervisorBackendOptions::from_backend_options(&options).is_err(),
                "default_memory_mb={value} must fail"
            );
        }
    }
}
