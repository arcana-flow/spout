use std::process::ExitCode;

use clap::Parser;
use spout::cli::Cli;

fn main() -> ExitCode {
    let cli = Cli::parse();
    #[cfg(windows)]
    if let Err(err) = prevent_worker_inheriting_caller_pipes() {
        eprintln!("error: could not isolate redirected standard handles: {err}");
        return ExitCode::FAILURE;
    }
    spout::runtime::run_cli(cli)
}

#[cfg(windows)]
fn prevent_worker_inheriting_caller_pipes() -> std::io::Result<()> {
    use windows_sys::Win32::Foundation::{
        HANDLE_FLAG_INHERIT, INVALID_HANDLE_VALUE, SetHandleInformation,
    };
    use windows_sys::Win32::Storage::FileSystem::{FILE_TYPE_PIPE, GetFileType};
    use windows_sys::Win32::System::Console::{
        GetStdHandle, STD_ERROR_HANDLE, STD_INPUT_HANDLE, STD_OUTPUT_HANDLE,
    };

    for stream in [STD_INPUT_HANDLE, STD_OUTPUT_HANDLE, STD_ERROR_HANDLE] {
        // SAFETY: The CLI borrows the standard handle without closing or replacing it.
        let handle = unsafe { GetStdHandle(stream) };
        if handle.is_null() || handle == INVALID_HANDLE_VALUE {
            continue;
        }
        // Detached workers get their own standard handles, but could also inherit the
        // caller's pipe ends through CreateProcess and keep the caller waiting for EOF.
        if unsafe { GetFileType(handle) } == FILE_TYPE_PIPE
            && unsafe { SetHandleInformation(handle, HANDLE_FLAG_INHERIT, 0) } == 0
        {
            return Err(std::io::Error::last_os_error());
        }
    }
    Ok(())
}
