//! Bounded subprocesses. Dropping an in-flight action terminates its helper.
use std::{
    env,
    ffi::OsStr,
    path::PathBuf,
    process::{ExitStatus, Stdio},
    time::Duration,
};

use anyhow::{Context, Result, ensure};
use tokio::{
    io::{AsyncBufReadExt, AsyncWriteExt, BufReader, Lines},
    process::{Child, ChildStdin, ChildStdout, Command},
    time::timeout,
};

use crate::options::executable;

pub fn sibling(name: &str) -> Result<PathBuf> {
    let exe = env::current_exe()?;
    let file_name = format!("{name}{}", env::consts::EXE_SUFFIX);
    let path = exe.with_file_name(&file_name);
    if path.is_file() {
        return Ok(path);
    }
    executable(name)
        .with_context(|| format!("Missing {file_name}. Build with cargo build --release --bins"))
}

pub fn command(program: impl AsRef<OsStr>) -> Command {
    let mut cmd = Command::new(program);
    cmd.stdin(Stdio::null()).kill_on_drop(true);
    cmd
}

pub fn isolate_process_group(cmd: &mut Command) -> &mut Command {
    #[cfg(unix)]
    {
        cmd.process_group(0);
    }
    #[cfg(windows)]
    {
        // CREATE_NEW_PROCESS_GROUP so Ctrl+C in the parent console does not
        // tear down workers before graceful cleanup runs.
        const CREATE_NEW_PROCESS_GROUP: u32 = 0x0000_0200;
        cmd.creation_flags(CREATE_NEW_PROCESS_GROUP);
    }
    cmd
}

pub async fn terminate_gracefully(child: &mut Child, grace: Duration) {
    #[cfg(unix)]
    {
        use rustix::process::{Pid, Signal, kill_process};
        if let Some(pid) = child.id().and_then(|id| Pid::from_raw(id as i32)) {
            let _ = kill_process(pid, Signal::TERM);
            if timeout(grace, child.wait()).await.is_err() {
                let _ = child.kill().await;
            }
        }
    }
    #[cfg(not(unix))]
    {
        let _ = grace;
        let _ = child.kill().await;
        let _ = child.wait().await;
    }
}

pub async fn output(cmd: &mut Command, limit: Duration) -> Result<Vec<u8>> {
    let name = cmd.as_std().get_program().to_string_lossy().into_owned();
    let result = timeout(limit, cmd.output())
        .await
        .with_context(|| format!("{name} timed out"))?
        .with_context(|| format!("Starting {name}"))?;
    ensure!(
        result.status.success(),
        "{name} exited with {}",
        result.status
    );
    Ok(result.stdout)
}

pub async fn run(program: &str, args: &[&str]) -> Result<String> {
    let bytes = output(command(program).args(args), Duration::from_secs(3)).await?;
    Ok(String::from_utf8(bytes)?.trim().to_owned())
}

/// A child that leads its own process group. Dropping it ends the whole group, including
/// helpers that still own its output.
pub struct Group {
    child: Child,
    #[cfg(windows)]
    job: Option<usize>,
}

impl Group {
    pub fn new(child: Child) -> Self {
        #[cfg(windows)]
        let job = child.id().and_then(attach_kill_on_close_job);
        Self {
            child,
            #[cfg(windows)]
            job,
        }
    }

    pub async fn wait(&mut self) -> std::io::Result<ExitStatus> {
        self.child.wait().await
    }
}

#[cfg(windows)]
fn attach_kill_on_close_job(pid: u32) -> Option<usize> {
    use std::mem::size_of;
    use windows_sys::Win32::{
        Foundation::CloseHandle,
        System::{
            JobObjects::{
                AssignProcessToJobObject, CreateJobObjectW, JOB_OBJECT_LIMIT_KILL_ON_JOB_CLOSE,
                JOBOBJECT_EXTENDED_LIMIT_INFORMATION, JobObjectExtendedLimitInformation,
                SetInformationJobObject,
            },
            Threading::{OpenProcess, PROCESS_SET_QUOTA, PROCESS_TERMINATE},
        },
    };
    unsafe {
        let job = CreateJobObjectW(std::ptr::null(), std::ptr::null());
        if job.is_null() {
            return None;
        }
        let mut info: JOBOBJECT_EXTENDED_LIMIT_INFORMATION = std::mem::zeroed();
        info.BasicLimitInformation.LimitFlags = JOB_OBJECT_LIMIT_KILL_ON_JOB_CLOSE;
        let ok = SetInformationJobObject(
            job,
            JobObjectExtendedLimitInformation,
            &info as *const _ as *const _,
            size_of::<JOBOBJECT_EXTENDED_LIMIT_INFORMATION>() as u32,
        );
        if ok == 0 {
            CloseHandle(job);
            return None;
        }
        let process = OpenProcess(PROCESS_SET_QUOTA | PROCESS_TERMINATE, 0, pid);
        if process.is_null() {
            CloseHandle(job);
            return None;
        }
        let assigned = AssignProcessToJobObject(job, process);
        CloseHandle(process);
        if assigned == 0 {
            CloseHandle(job);
            return None;
        }
        Some(job as usize)
    }
}

impl Drop for Group {
    fn drop(&mut self) {
        #[cfg(unix)]
        if let Some(pid) = self
            .child
            .id()
            .and_then(|id| rustix::process::Pid::from_raw(id as i32))
        {
            let _ = rustix::process::kill_process_group(pid, rustix::process::Signal::KILL);
        }
        #[cfg(windows)]
        if let Some(job) = self.job.take() {
            unsafe {
                windows_sys::Win32::Foundation::CloseHandle(job as _);
            }
        }
        let _ = self.child.start_kill();
    }
}

pub struct Worker {
    pub child: Child,
    pub writer: Option<ChildStdin>,
    pub reader: Lines<BufReader<ChildStdout>>,
}

impl Worker {
    pub fn start(name: &str) -> Result<Self> {
        let mut cmd = command(sibling(name)?);
        cmd.stdin(Stdio::piped()).stdout(Stdio::piped());
        isolate_process_group(&mut cmd);
        let mut child = cmd.spawn().with_context(|| format!("Starting {name}"))?;
        let writer = child.stdin.take();
        let reader = BufReader::new(child.stdout.take().context("Missing worker output")?).lines();
        Ok(Self {
            child,
            writer,
            reader,
        })
    }

    pub fn stdin(&mut self) -> Result<&mut ChildStdin> {
        self.writer.as_mut().context("Worker stdin closed")
    }

    #[cfg_attr(not(target_os = "linux"), allow(dead_code))]
    pub async fn expect(&mut self, expected: &str) -> Result<()> {
        let line = timeout(Duration::from_secs(2), self.reader.next_line())
            .await
            .context("Wayland input timed out")??;
        ensure!(
            line.as_deref() == Some(expected),
            "Wayland input worker closed"
        );
        Ok(())
    }

    #[cfg_attr(not(target_os = "linux"), allow(dead_code))]
    pub async fn input(&mut self, event: serde_json::Value) -> Result<()> {
        timeout(
            Duration::from_secs(2),
            self.stdin()?.write_all(format!("{event}\n").as_bytes()),
        )
        .await??;
        self.expect("ok").await
    }
}
