use super::*;

pub(super) fn publish(
    parent: &File,
    name: &str,
    lease: impl FnOnce() -> Result<(), AgentError>,
    published: &mut bool,
) -> Result<OpenedFile, AgentError> {
    lease()?;
    let handle = desk_file_recovery::create_new_directory(parent, name).map_err(|_| refused())?;
    *published = true;
    windows_opened(handle)
}
