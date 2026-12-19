use std::{
    fs::OpenOptions,
    io,
    process::{ExitStatus, Stdio},
};

use process_wrap::tokio::{ChildWrapper, CommandWrap, CreationFlags, JobObject, KillOnDrop};
use tokio::{
    net::windows::named_pipe::{NamedPipeServer, ServerOptions},
    process::Command,
};
use windows::Win32::System::Threading::CREATE_NO_WINDOW;

pub(super) async fn spawn(
    mut command: Command,
) -> io::Result<(Child, NamedPipeServer, NamedPipeServer)> {
    let (stdout, stdout_writer) = pipe().await?;
    let (stderr, stderr_writer) = pipe().await?;
    command.stdout(stdout_writer).stderr(stderr_writer);
    let mut wrapped = CommandWrap::from(command);
    // Piped commands need no console. JobObject sets its own creation flags,
    // so pass ours through the wrapper rather than directly to Command.
    let inner = wrapped
        .wrap(KillOnDrop)
        .wrap(CreationFlags(CREATE_NO_WINDOW.0))
        .wrap(JobObject)
        .spawn()?;
    Ok((Child(inner), stdout, stderr))
}

pub(super) struct Child(Box<dyn ChildWrapper>);

impl Child {
    pub(super) async fn leader_exited(&mut self) -> io::Result<()> {
        // Use the leader's handle. Job-wide wait comes after job-wide termination.
        self.0.inner_mut().wait().await.map(|_| ())
    }

    pub(super) fn stop(&mut self) -> io::Result<()> {
        self.0.start_kill()
    }

    pub(super) async fn wait(&mut self) -> io::Result<ExitStatus> {
        self.0.wait().await
    }
}

async fn pipe() -> io::Result<(NamedPipeServer, Stdio)> {
    // Tokio's anonymous child pipes use blocking pool reads on Windows. Two of those
    // can starve each other (or a job wait) when the pool is saturated. Open an overlapped
    // read end and give the child an ordinary synchronous write handle instead.
    let mut id = [0; 16];
    getrandom::fill(&mut id).map_err(io::Error::other)?;
    let id = u128::from_ne_bytes(id);
    let name = format!(r"\\.\pipe\agentor-exec-{id:032x}");
    let reader = ServerOptions::new()
        .access_inbound(true)
        .access_outbound(false)
        .first_pipe_instance(true)
        .max_instances(1)
        .reject_remote_clients(true)
        .create(&name)?;
    let writer = OpenOptions::new().write(true).open(name)?;
    // Mio registered the server before it had a client; connect arms the overlapped reads.
    reader.connect().await?;
    Ok((reader, Stdio::from(writer)))
}
