use super::*;

pub fn capture_with_timeout(command: &mut Command, timeout: Duration) -> Result<Vec<u8>> {
    let output = run_command_with_timeout(command, timeout, 4 * 1024 * 1024)?;
    if output.timed_out {
        return Err(invalid(format!(
            "command timed out after {}ms",
            timeout.as_millis()
        ))
        .into());
    }
    if !output.status.success() {
        let stderr_full = String::from_utf8_lossy(&output.stderr);
        let trimmed = stderr_full.trim();
        let bounded = if trimmed.len() <= 2048 {
            trimmed
        } else {
            let mut end = 2048;
            while end > 0 && !trimmed.is_char_boundary(end) {
                end -= 1;
            }
            &trimmed[..end]
        };
        return Err(invalid(format!("command failed ({}): {bounded}", output.status)).into());
    }
    Ok(output.stdout)
}

pub struct BoundedOutput {
    pub status: std::process::ExitStatus,
    pub stdout: Vec<u8>,
    pub stderr: Vec<u8>,
    pub duration_ms: u64,
    pub timed_out: bool,
    pub structured: Option<Vec<u8>>,
    pub cancelled: bool,
}

fn set_fd_nonblocking(fd: i32) {
    unsafe {
        let flags = libc::fcntl(fd, libc::F_GETFL);
        if flags >= 0 && (flags & libc::O_NONBLOCK) == 0 {
            let _ = libc::fcntl(fd, libc::F_SETFL, flags | libc::O_NONBLOCK);
        }
    }
}

#[derive(Copy, Clone, Eq, PartialEq)]
enum DrainState {
    Eof,
    WouldBlock,
    BudgetReached,
}

fn drain_pipe_nonblocking(
    reader: &mut impl Read,
    kept: &mut Vec<u8>,
    max_output_bytes: usize,
    chunk: &mut [u8],
) -> DrainState {
    // Bound each poll turn to 4 reads (<=256 KiB) so a noisy child can never starve the
    // sibling pipe or bypass timeout / post-exit deadline enforcement on the shared thread.
    for _ in 0..4 {
        match reader.read(chunk) {
            Ok(0) => return DrainState::Eof,
            Ok(read) => {
                if kept.len() < max_output_bytes {
                    let remaining = max_output_bytes - kept.len();
                    kept.extend_from_slice(&chunk[..read.min(remaining)]);
                }
            }
            Err(e) if e.kind() == std::io::ErrorKind::Interrupted => continue,
            Err(e) if e.kind() == std::io::ErrorKind::WouldBlock => return DrainState::WouldBlock,
            Err(_) => return DrainState::Eof,
        }
    }
    DrainState::BudgetReached
}

pub fn run_command_with_timeout(
    command: &mut Command,
    timeout: Duration,
    max_output_bytes: usize,
) -> Result<BoundedOutput> {
    run_command_with_timeout_tracked(command, timeout, max_output_bytes, None, None)
}

pub fn run_command_with_timeout_tracked(
    command: &mut Command,
    timeout: Duration,
    max_output_bytes: usize,
    active_pgid: Option<&AtomicI32>,
    active_pgids: Option<&Mutex<BTreeSet<i32>>>,
) -> Result<BoundedOutput> {
    let started = Instant::now();
    crate::runner::finalize_cargo_exec_env(command);
    if command.get_envs().all(|(k, _)| k != "PATH")
        && let Some(aug_path) = crate::catalog::augmented_user_path()
    {
        command.env("PATH", aug_path);
    }
    command.stdin(Stdio::null());
    command.stdout(Stdio::piped());
    command.stderr(Stdio::piped());
    command.process_group(0);
    #[cfg(target_os = "linux")]
    {
        let nice_inc = crate::pressure::effective_child_nice_increment();
        unsafe {
            command.pre_exec(move || {
                let _ = libc::prctl(libc::PR_SET_PDEATHSIG, libc::SIGKILL);
                if nice_inc > 0 {
                    let _ = libc::setpriority(libc::PRIO_PROCESS, 0, nice_inc);
                }
                Ok(())
            });
        }
    }
    let mut child = command.spawn()?;
    let pid = child.id();
    if let Some(active) = active_pgid
        && let Ok(pgid) = i32::try_from(pid)
    {
        active.store(pgid, Ordering::Release);
    }
    let mut already_cancelled = false;
    if let Some(active) = active_pgids
        && let Ok(pgid) = i32::try_from(pid)
    {
        let mut guard = active
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        if guard.contains(&i32::MIN) {
            already_cancelled = true;
        } else {
            guard.insert(pgid);
        }
    }
    struct PgidReset<'a> {
        single: Option<&'a AtomicI32>,
        many: Option<&'a Mutex<BTreeSet<i32>>>,
        pid: u32,
    }
    impl Drop for PgidReset<'_> {
        fn drop(&mut self) {
            if let Some(active) = self.single {
                active.store(0, Ordering::Release);
            }
            if let Some(active) = self.many
                && let Ok(pgid) = i32::try_from(self.pid)
            {
                active
                    .lock()
                    .unwrap_or_else(|poisoned| poisoned.into_inner())
                    .remove(&pgid);
            }
        }
    }
    let _pgid_reset = PgidReset {
        single: active_pgid,
        many: active_pgids,
        pid,
    };
    if already_cancelled
        && let Ok(pgid) = i32::try_from(pid)
        && pgid > 0
    {
        unsafe {
            let _ = libc::kill(-pgid, libc::SIGKILL);
        }
        let _ = child.kill();
    }
    use std::os::unix::io::AsRawFd;

    let mut stdout_pipe = child
        .stdout
        .take()
        .ok_or_else(|| invalid("missing piped stdout"))?;
    let mut stderr_pipe = child
        .stderr
        .take()
        .ok_or_else(|| invalid("missing piped stderr"))?;
    let stdout_fd = stdout_pipe.as_raw_fd();
    let stderr_fd = stderr_pipe.as_raw_fd();
    set_fd_nonblocking(stdout_fd);
    set_fd_nonblocking(stderr_fd);

    let mut stdout = Vec::with_capacity(max_output_bytes.min(64 * 1024));
    let mut stderr = Vec::with_capacity(max_output_bytes.min(16 * 1024));
    let mut chunk = [0_u8; 64 * 1024];
    let mut stdout_open = true;
    let mut stderr_open = true;
    let mut timed_out = false;
    let mut exit_status: Option<std::process::ExitStatus> = None;
    let mut post_exit_deadline: Option<Instant> = None;
    let mut poll_ms: i32 = 2;

    loop {
        if exit_status.is_none() {
            if let Some(st) = child.try_wait()? {
                exit_status = Some(st);
                if let Ok(pgid) = i32::try_from(pid)
                    && pgid > 0
                {
                    unsafe {
                        let _ = libc::kill(-pgid, libc::SIGKILL);
                    }
                }
                post_exit_deadline = Some(Instant::now() + Duration::from_millis(250));
            } else if started.elapsed() >= timeout {
                timed_out = true;
                if let Ok(pgid) = i32::try_from(pid)
                    && pgid > 0
                {
                    unsafe {
                        let _ = libc::kill(-pgid, libc::SIGKILL);
                    }
                }
                let _ = child.kill();
                exit_status = Some(child.wait()?);
                post_exit_deadline = Some(Instant::now() + Duration::from_millis(250));
            }
        }

        if exit_status.is_some() && !stdout_open && !stderr_open {
            break;
        }
        if let Some(deadline) = post_exit_deadline
            && Instant::now() >= deadline
        {
            break;
        }

        let mut pfds = [
            libc::pollfd {
                fd: if stdout_open { stdout_fd } else { -1 },
                events: libc::POLLIN,
                revents: 0,
            },
            libc::pollfd {
                fd: if stderr_open { stderr_fd } else { -1 },
                events: libc::POLLIN,
                revents: 0,
            },
        ];
        let wait_ms = if let Some(deadline) = post_exit_deadline {
            let rem = deadline.saturating_duration_since(Instant::now());
            i32::try_from(rem.as_millis().min(25)).unwrap_or(25)
        } else {
            let rem = timeout.saturating_sub(started.elapsed());
            let rem_ms = i32::try_from(rem.as_millis().max(1).min(poll_ms as u128)).unwrap_or(poll_ms);
            poll_ms = (poll_ms * 2).min(20);
            rem_ms
        };

        let rc = if stdout_open || stderr_open {
            unsafe { libc::poll(pfds.as_mut_ptr(), 2, wait_ms) }
        } else {
            std::thread::sleep(Duration::from_millis(u64::try_from(wait_ms.max(1)).unwrap_or(1)));
            0
        };
        if rc < 0 {
            if std::io::Error::last_os_error().kind() == std::io::ErrorKind::Interrupted {
                continue;
            }
            return Err(std::io::Error::last_os_error().into());
        }
        if rc > 0 {
            poll_ms = 2;
            if stdout_open && pfds[0].revents != 0 {
                if (pfds[0].revents & libc::POLLNVAL) != 0 {
                    stdout_open = false;
                } else {
                    match drain_pipe_nonblocking(
                        &mut stdout_pipe,
                        &mut stdout,
                        max_output_bytes,
                        &mut chunk,
                    ) {
                        DrainState::Eof => stdout_open = false,
                        DrainState::WouldBlock
                            if (pfds[0].revents & (libc::POLLHUP | libc::POLLERR)) != 0 =>
                        {
                            stdout_open = false;
                        }
                        DrainState::WouldBlock | DrainState::BudgetReached => {}
                    }
                }
            }
            if stderr_open && pfds[1].revents != 0 {
                if (pfds[1].revents & libc::POLLNVAL) != 0 {
                    stderr_open = false;
                } else {
                    match drain_pipe_nonblocking(
                        &mut stderr_pipe,
                        &mut stderr,
                        max_output_bytes,
                        &mut chunk,
                    ) {
                        DrainState::Eof => stderr_open = false,
                        DrainState::WouldBlock
                            if (pfds[1].revents & (libc::POLLHUP | libc::POLLERR)) != 0 =>
                        {
                            stderr_open = false;
                        }
                        DrainState::WouldBlock | DrainState::BudgetReached => {}
                    }
                }
            }
        }
    }

    let status = match exit_status {
        Some(st) => st,
        None => child.wait()?,
    };
    let duration_ms = u64::try_from(started.elapsed().as_millis()).unwrap_or(u64::MAX);
    let cancelled = !timed_out
        && status
            .signal()
            .is_some_and(|signal| matches!(signal, libc::SIGKILL | libc::SIGTERM));
    Ok(BoundedOutput {
        status,
        stdout,
        stderr,
        duration_ms,
        timed_out,
        structured: None,
        cancelled,
    })
}


