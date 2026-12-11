//! Bounded subprocesses: concurrent pipe drains, timeout, and no command shell.
use codex_companion_core::{CompanionError, Result};
use std::{
    io::{Read, Write},
    process::{Command, Stdio},
    thread,
    time::{Duration, Instant},
};
pub(crate) struct ProcessOutput {
    pub success: bool,
    pub stdout: Vec<u8>,
    pub stderr: Vec<u8>,
}
pub(crate) fn run(
    command: &mut Command,
    input: Vec<u8>,
    timeout: Duration,
) -> Result<ProcessOutput> {
    #[cfg(unix)]
    {
        use std::os::unix::process::CommandExt;
        command.process_group(0);
    }
    let mut child = command
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .map_err(|e| CompanionError::InvalidConfig(format!("无法启动子进程: {e}")))?;
    let mut stdin = child.stdin.take().unwrap();
    thread::spawn(move || {
        let _ = stdin.write_all(&input);
    });
    let stdout = child.stdout.take().unwrap();
    let stderr = child.stderr.take().unwrap();
    let read = |pipe: Box<dyn Read + Send>| {
        let (sender, receiver) = std::sync::mpsc::sync_channel(1);
        thread::spawn(move || {
            let mut bytes = Vec::new();
            let result = pipe
                .take(4 * 1024 * 1024 + 1)
                .read_to_end(&mut bytes)
                .map(|_| bytes);
            let _ = sender.send(result);
        });
        receiver
    };
    let out = read(Box::new(stdout));
    let err = read(Box::new(stderr));
    let deadline = Instant::now() + timeout;
    let status = loop {
        match child.try_wait() {
            Ok(Some(status)) => break Some(status),
            Ok(None) if Instant::now() < deadline => thread::sleep(Duration::from_millis(15)),
            _ => {
                let _ = child.kill();
                let _ = child.wait();
                break None;
            }
        }
    };
    #[cfg(unix)]
    unsafe {
        // Only the process group created above is signaled; descendants may
        // otherwise retain pipe handles after the direct child exits.
        unsafe extern "C" {
            fn kill(pid: i32, signal: i32) -> i32;
        }
        kill(-(child.id() as i32), 9);
    }
    // Killing SSH closes all pipes. Avoid exposing child output in errors:
    // remote config and validation output can contain credentials.
    // A detached child on platforms without process groups must never keep
    // the caller blocked while retaining an inherited output pipe.
    let stdout = out
        .recv_timeout(Duration::from_millis(250))
        .ok()
        .and_then(|r| r.ok())
        .unwrap_or_default();
    let stderr = err
        .recv_timeout(Duration::from_millis(250))
        .ok()
        .and_then(|r| r.ok())
        .unwrap_or_default();
    let status =
        status.ok_or_else(|| CompanionError::InvalidConfig("子进程超时，已停止".into()))?;
    if stdout.len() > 4 * 1024 * 1024 || stderr.len() > 4 * 1024 * 1024 {
        return Err(CompanionError::InvalidConfig("子进程输出超过上限".into()));
    }
    Ok(ProcessOutput {
        success: status.success(),
        stdout,
        stderr,
    })
}

#[cfg(all(test, unix))]
mod tests {
    use super::*;
    #[test]
    fn timeout_terminates_owned_children_that_hold_output_pipes() {
        let started = Instant::now();
        let result = run(
            Command::new("sh").args(["-c", "sleep 30 & wait"]),
            vec![],
            Duration::from_millis(150),
        );
        assert!(result.is_err());
        assert!(started.elapsed() < Duration::from_secs(3));
    }
}
