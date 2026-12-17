use std::{
    io,
    process::{ExitStatus, Stdio},
    time::Duration,
};

use process_wrap::tokio::{ChildWrapper, CommandWrap, KillOnDrop, ProcessGroup};
use rustix::{
    io::Errno,
    process::{Pid, WaitId, WaitIdOptions, WaitIdStatus, waitid},
};
use tokio::{
    process::{ChildStderr, ChildStdout, Command},
    time::sleep,
};

pub(super) async fn spawn(mut command: Command) -> io::Result<(Child, ChildStdout, ChildStderr)> {
    command.stdout(Stdio::piped()).stderr(Stdio::piped());
    let mut wrapped = CommandWrap::from(command);
    let inner = wrapped
        .wrap(KillOnDrop)
        .wrap(ProcessGroup::leader())
        .spawn()?;
    let leader = inner
        .id()
        .and_then(|id| i32::try_from(id).ok())
        .and_then(Pid::from_raw)
        .ok_or_else(|| io::Error::other("spawned child has no process group leader PID"))?;
    let mut child = Child {
        inner,
        leader: Some(leader),
    };
    let stdout = child
        .inner
        .stdout()
        .take()
        .ok_or_else(|| io::Error::other("missing stdout pipe"))?;
    let stderr = child
        .inner
        .stderr()
        .take()
        .ok_or_else(|| io::Error::other("missing stderr pipe"))?;
    Ok((child, stdout, stderr))
}

pub(super) struct Child {
    inner: Box<dyn ChildWrapper>,
    leader: Option<Pid>,
}

impl Child {
    pub(super) async fn leader_exited(&mut self) -> io::Result<()> {
        let leader = self
            .leader
            .ok_or_else(|| io::Error::other("missing process group leader"))?;
        // WNOWAIT holds onto the PID through termination of the group.
        while observe(leader)?.is_none() {
            sleep(Duration::from_millis(10)).await;
        }
        Ok(())
    }

    pub(super) fn stop(&mut self) -> io::Result<()> {
        let Some(leader) = self.leader.take() else {
            return Ok(());
        };
        // Refuse to signal a numeric PGID if the leader is no longer our waitable child.
        observe(leader)?;
        match self.inner.start_kill() {
            Err(error) if error.raw_os_error() == Some(Errno::SRCH.raw_os_error()) => Ok(()),
            result => result,
        }
    }

    pub(super) async fn wait(&mut self) -> io::Result<ExitStatus> {
        // Reap the leader without process-wrap's group wait: ordinary grandchildren are not
        // waitable by this application, and a wait for other children is outside our contract.
        self.inner.inner_mut().wait().await
    }
}

impl Drop for Child {
    fn drop(&mut self) {
        let _ = self.stop();
    }
}

fn observe(leader: Pid) -> io::Result<Option<WaitIdStatus>> {
    loop {
        match waitid(
            WaitId::Pid(leader),
            WaitIdOptions::EXITED | WaitIdOptions::NOHANG | WaitIdOptions::NOWAIT,
        ) {
            Err(Errno::INTR) => continue,
            result => return result.map_err(Into::into),
        }
    }
}
