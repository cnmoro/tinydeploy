//! Everything that differs between operating systems.

pub use imp::*;

#[cfg(unix)]
mod imp {
    use std::ffi::OsStr;
    use std::fs;
    use std::io;
    use std::os::unix::ffi::OsStrExt;
    use std::os::unix::fs::{OpenOptionsExt, PermissionsExt};
    use std::os::unix::process::CommandExt;
    use std::path::{Path, PathBuf};
    use std::process::{Child, Command};

    /// Permissions of a file about to be created.
    pub fn create_mode(options: &mut fs::OpenOptions, mode: u32) {
        options.mode(mode);
    }

    pub fn set_mode(path: &Path, mode: u32) -> io::Result<()> {
        fs::set_permissions(path, fs::Permissions::from_mode(mode))
    }

    /// New files are readable only by their owner from here on.
    pub fn private_umask() {
        // SAFETY: umask only changes the permissions of files created from now on.
        unsafe { libc::umask(0o077) };
    }

    pub fn canonicalize(path: &Path) -> io::Result<PathBuf> {
        fs::canonicalize(path)
    }

    /// A path written the way scripts expect it.
    pub fn script_path(path: &Path) -> String {
        path.display().to_string()
    }

    pub fn path_from_bytes(bytes: &[u8]) -> PathBuf {
        PathBuf::from(OsStr::from_bytes(bytes))
    }

    pub fn path_bytes(path: &Path) -> &[u8] {
        path.as_os_str().as_bytes()
    }

    pub fn symlink(target: &Path, link: &Path) -> io::Result<()> {
        std::os::unix::fs::symlink(target, link)
    }

    /// A child process together with everything it starts.
    pub struct Tree(i32);

    impl Tree {
        pub fn spawn(command: &mut Command) -> io::Result<(Child, Tree)> {
            let child = command.process_group(0).spawn()?;
            let group = child.id() as i32;
            Ok((child, Tree(group)))
        }

        /// Asks the processes to stop.
        pub fn terminate(&self) {
            self.signal(libc::SIGTERM);
        }

        pub fn kill(&self) {
            self.signal(libc::SIGKILL);
        }

        fn signal(&self, signal: i32) {
            // SAFETY: kill has no memory effects; a negative pid addresses the group.
            unsafe { libc::kill(-self.0, signal) };
        }
    }

    /// The program to run for an interpreter named in a step.
    pub fn interpreter(name: &str) -> PathBuf {
        PathBuf::from(name)
    }

    /// Percentage of the filesystem holding `path` that is in use.
    pub fn disk_percent(path: &Path) -> Option<u8> {
        let c = std::ffi::CString::new(path.as_os_str().as_bytes()).ok()?;
        // SAFETY: `stat` is plain data and statvfs only writes into it.
        let mut stat: libc::statvfs = unsafe { std::mem::zeroed() };
        // SAFETY: both pointers are valid for the duration of the call.
        if unsafe { libc::statvfs(c.as_ptr(), &mut stat) } != 0 {
            return None;
        }
        // The field types differ between systems.
        #[allow(clippy::unnecessary_cast)]
        let (blocks, free, available) = (
            stat.f_blocks as u64,
            stat.f_bfree as u64,
            stat.f_bavail as u64,
        );
        let used = blocks.saturating_sub(free) as f64;
        let total = used + available as f64;
        (total > 0.0).then(|| (used * 100.0 / total).round() as u8)
    }

    /// Turns the terminal echo on or off while a secret is typed.
    pub fn set_echo(on: bool) {
        // SAFETY: termios is plain data; both calls only use the pointer passed in.
        unsafe {
            let mut term: libc::termios = std::mem::zeroed();
            if libc::tcgetattr(0, &mut term) == 0 {
                if on {
                    term.c_lflag |= libc::ECHO;
                } else {
                    term.c_lflag &= !libc::ECHO;
                }
                libc::tcsetattr(0, libc::TCSANOW, &term);
            }
        }
    }
}

#[cfg(windows)]
mod imp {
    use std::fs;
    use std::io;
    use std::os::windows::ffi::OsStrExt;
    use std::os::windows::io::AsRawHandle;
    use std::os::windows::process::CommandExt;
    use std::path::{Path, PathBuf};
    use std::process::{Child, Command};
    use std::sync::OnceLock;
    use windows_sys::Win32::Foundation::{CloseHandle, HANDLE};
    use windows_sys::Win32::Storage::FileSystem::GetDiskFreeSpaceExW;
    use windows_sys::Win32::System::Console::{
        ENABLE_ECHO_INPUT, GetConsoleMode, GetStdHandle, STD_INPUT_HANDLE, SetConsoleMode,
    };
    use windows_sys::Win32::System::JobObjects::{
        AssignProcessToJobObject, CreateJobObjectW, TerminateJobObject,
    };
    use windows_sys::Win32::System::Threading::CREATE_NEW_PROCESS_GROUP;

    // Windows has no permission bits: access is inherited from the folder.
    pub fn create_mode(_options: &mut fs::OpenOptions, _mode: u32) {}

    pub fn set_mode(_path: &Path, _mode: u32) -> io::Result<()> {
        Ok(())
    }

    pub fn private_umask() {}

    /// Like `fs::canonicalize`, without the `\\?\` prefix that Git, bash and
    /// tar do not understand.
    pub fn canonicalize(path: &Path) -> io::Result<PathBuf> {
        let full = fs::canonicalize(path)?;
        let text = full.to_string_lossy();
        Ok(match text.strip_prefix(r"\\?\") {
            Some(rest) => match rest.strip_prefix(r"UNC\") {
                Some(share) => PathBuf::from(format!(r"\\{share}")),
                None => PathBuf::from(rest),
            },
            None => full,
        })
    }

    /// Forward slashes survive every shell, and Windows accepts them.
    pub fn script_path(path: &Path) -> String {
        path.display().to_string().replace('\\', "/")
    }

    /// Git always writes paths as UTF-8 on Windows.
    pub fn path_from_bytes(bytes: &[u8]) -> PathBuf {
        PathBuf::from(String::from_utf8_lossy(bytes).into_owned())
    }

    pub fn path_bytes(path: &Path) -> &[u8] {
        path.as_os_str().as_encoded_bytes()
    }

    pub fn symlink(target: &Path, link: &Path) -> io::Result<()> {
        let resolved = link.parent().map(|p| p.join(target));
        if resolved.is_some_and(|p| p.is_dir()) {
            std::os::windows::fs::symlink_dir(target, link)
        } else {
            std::os::windows::fs::symlink_file(target, link)
        }
    }

    /// A child process together with everything it starts, held in a job object.
    pub struct Tree(HANDLE);

    impl Tree {
        pub fn spawn(command: &mut Command) -> io::Result<(Child, Tree)> {
            let child = command.creation_flags(CREATE_NEW_PROCESS_GROUP).spawn()?;
            // SAFETY: both arguments are optional; the handle is checked below.
            let job = unsafe { CreateJobObjectW(std::ptr::null(), std::ptr::null()) };
            if !job.is_null() {
                // SAFETY: both handles are valid while `child` and `job` live.
                unsafe { AssignProcessToJobObject(job, child.as_raw_handle() as HANDLE) };
            }
            Ok((child, Tree(job)))
        }

        /// Windows cannot ask a process tree to stop, so this ends it at once.
        pub fn terminate(&self) {
            self.kill();
        }

        pub fn kill(&self) {
            if !self.0.is_null() {
                // SAFETY: the job handle is owned by `self`.
                unsafe { TerminateJobObject(self.0, 1) };
            }
        }
    }

    impl Drop for Tree {
        // Closing the handle leaves background processes running, as on Unix.
        fn drop(&mut self) {
            if !self.0.is_null() {
                // SAFETY: the handle is closed exactly once.
                unsafe { CloseHandle(self.0) };
            }
        }
    }

    /// Where Git for Windows is installed; it provides `bash` and the Unix tools.
    fn git_root() -> Option<&'static Path> {
        static ROOT: OnceLock<Option<PathBuf>> = OnceLock::new();
        ROOT.get_or_init(|| {
            let out = Command::new("git").arg("--exec-path").output().ok()?;
            let exec = PathBuf::from(String::from_utf8_lossy(&out.stdout).trim().to_string());
            exec.ancestors()
                .find(|p| p.join("bin").join("bash.exe").is_file())
                .map(Path::to_path_buf)
        })
        .as_deref()
    }

    /// The program to run for an interpreter named in a step. `bash`, `sh` and
    /// Unix paths such as `/bin/bash` resolve to the ones shipped with Git, not
    /// to the `bash.exe` of the Windows Subsystem for Linux.
    pub fn interpreter(name: &str) -> PathBuf {
        let unix_path = name.starts_with('/');
        let short = name.rsplit('/').next().unwrap_or(name);
        if (unix_path || matches!(short, "bash" | "sh"))
            && let Some(root) = git_root()
        {
            for dir in ["bin", "usr/bin"] {
                let candidate = root.join(dir).join(format!("{short}.exe"));
                if candidate.is_file() {
                    return candidate;
                }
            }
        }
        PathBuf::from(if unix_path { short } else { name })
    }

    /// Percentage of the drive holding `path` that is in use.
    pub fn disk_percent(path: &Path) -> Option<u8> {
        let wide: Vec<u16> = path.as_os_str().encode_wide().chain([0]).collect();
        let (mut available, mut total, mut free) = (0u64, 0u64, 0u64);
        // SAFETY: the path is NUL-terminated and the pointers outlive the call.
        let ok =
            unsafe { GetDiskFreeSpaceExW(wide.as_ptr(), &mut available, &mut total, &mut free) };
        if ok == 0 {
            return None;
        }
        let used = total.saturating_sub(free) as f64;
        let usable = used + available as f64;
        (usable > 0.0).then(|| (used * 100.0 / usable).round() as u8)
    }

    /// Turns the console echo on or off while a secret is typed.
    pub fn set_echo(on: bool) {
        // SAFETY: the calls only read and write the local `mode`.
        unsafe {
            let input = GetStdHandle(STD_INPUT_HANDLE);
            let mut mode = 0;
            if GetConsoleMode(input, &mut mode) != 0 {
                let mode = if on {
                    mode | ENABLE_ECHO_INPUT
                } else {
                    mode & !ENABLE_ECHO_INPUT
                };
                SetConsoleMode(input, mode);
            }
        }
    }
}
