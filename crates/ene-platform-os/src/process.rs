use process_wrap::tokio::{CommandWrap, KillOnDrop};

/// Keeps the child and its descendants in one group or job that dies on drop.
pub fn contain(command: &mut CommandWrap) {
    #[cfg(unix)]
    command.wrap(process_wrap::tokio::ProcessGroup::leader());
    #[cfg(windows)]
    {
        // The job wrapper takes its creation flags from the registered wrapper.
        command.wrap(process_wrap::tokio::CreationFlags(
            windows::Win32::System::Threading::CREATE_NO_WINDOW,
        ));
        command.wrap(process_wrap::tokio::JobObject);
    }
    command.wrap(KillOnDrop);
}
