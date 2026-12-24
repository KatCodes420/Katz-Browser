use std::{
    ffi::CString,
    io,
    mem::size_of,
    os::fd::{AsRawFd, FromRawFd, OwnedFd},
    os::unix::ffi::OsStrExt,
    path::Path,
};

const ADDRESS_SPACE_LIMIT: u64 = 2 * 1024 * 1024 * 1024;
const OPEN_FILE_LIMIT: u64 = 128;

const PR_GET_SECUREBITS: libc::c_int = 27;
const PR_GET_NO_NEW_PRIVS: libc::c_int = 39;
const SECBIT_NOROOT: libc::c_int = 1 << 0;
const SECBIT_NOROOT_LOCKED: libc::c_int = 1 << 1;

const RENDERER_TOOL_PATH: &str = "/usr/bin:/bin";
const RENDERER_HOST_UID_ENV: &str = "KATZ_RENDERER_EXPECTED_HOST_UID";
const RENDERER_HOST_GID_ENV: &str = "KATZ_RENDERER_EXPECTED_HOST_GID";

// Linux 6.15 open_tree_attr syscall number, shared by x86_64 and AArch64.
#[cfg(any(target_arch = "x86_64", target_arch = "aarch64"))]
const SYS_OPEN_TREE_ATTR: libc::c_long = 467;

// File metadata mutation syscall numbers from the Linux x86-64 syscall table.
// Keep this separate from libc constants so newer kernel calls are covered
// even when the installed libc crate does not define their names.
#[cfg(target_arch = "x86_64")]
const FILE_METADATA_MUTATION_SYSCALLS: &[(&str, libc::c_long)] = &[
    ("chmod", 90),
    ("fchmod", 91),
    ("chown", 92),
    ("fchown", 93),
    ("lchown", 94),
    ("utime", 132),
    ("setxattr", 188),
    ("lsetxattr", 189),
    ("fsetxattr", 190),
    ("removexattr", 197),
    ("lremovexattr", 198),
    ("fremovexattr", 199),
    ("utimes", 235),
    ("fchownat", 260),
    ("futimesat", 261),
    ("fchmodat", 268),
    ("utimensat", 280),
    ("fchmodat2", 452),
    ("setxattrat", 463),
    ("removexattrat", 466),
    ("file_setattr", 469),
];

// AArch64 uses the generic Linux syscall table for these operations.
#[cfg(target_arch = "aarch64")]
const FILE_METADATA_MUTATION_SYSCALLS: &[(&str, libc::c_long)] = &[
    ("setxattr", 5),
    ("lsetxattr", 6),
    ("fsetxattr", 7),
    ("removexattr", 14),
    ("lremovexattr", 15),
    ("fremovexattr", 16),
    ("fchmod", 52),
    ("fchmodat", 53),
    ("fchownat", 54),
    ("fchown", 55),
    ("utimensat", 88),
    ("fchmodat2", 452),
    ("setxattrat", 463),
    ("removexattrat", 466),
    ("file_setattr", 469),
];

#[repr(C)]
struct LinuxCapabilityHeader {
    version: u32,
    pid: libc::pid_t,
}

#[repr(C)]
#[derive(Clone, Copy, Default)]
struct LinuxCapabilityData {
    effective: u32,
    permitted: u32,
    inheritable: u32,
}

// _LINUX_CAPABILITY_VERSION_3: two 32-bit capability words.
const LINUX_CAPABILITY_VERSION_3: u32 = 0x2008_0522;

const RENDERER_MEMORY_LIMIT_BYTES: u64 = 2 * 1024 * 1024 * 1024;
const RENDERER_TASK_LIMIT: u64 = 128;
const CGROUP_CPU_PERIOD_US: u64 = 100_000;
const CGROUP_CPU_RATE_PERCENT: u64 = 80;
const CGROUP2_SUPER_MAGIC: u64 = 0x6367_7270;

static NEXT_RENDERER_CGROUP_ID: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);

/// One delegated cgroup v2 directory reserved for a renderer process.
///
/// The cgroup is created and configured by the browser process. The renderer
/// is moved into it in the pre-exec hook, before its executable starts.
#[derive(Debug)]
pub(super) struct RendererCgroup {
    directory: Option<std::path::PathBuf>,
    procs_fd: Option<OwnedFd>,
}

impl RendererCgroup {
    pub(super) fn prepare_from_env() -> io::Result<Option<Self>> {
        let Some(root) = std::env::var_os("KATZ_RENDERER_CGROUP_ROOT") else {
            return Ok(None);
        };

        if root.is_empty() {
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                "KATZ_RENDERER_CGROUP_ROOT cannot be empty",
            ));
        }

        Self::prepare_under_root(Path::new(&root)).map(Some)
    }

    fn prepare_under_root(root: &Path) -> io::Result<Self> {
        if !root.is_absolute() {
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                "renderer cgroup delegation root must be absolute",
            ));
        }

        let root = std::fs::canonicalize(root)?;
        if !std::fs::metadata(&root)?.is_dir() {
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                "renderer cgroup delegation root is not a directory",
            ));
        }

        ensure_cgroup2_filesystem(&root)?;
        require_cgroup_controllers(&root.join("cgroup.controllers"), &["cpu", "memory", "pids"])?;
        require_cgroup_controllers(
            &root.join("cgroup.subtree_control"),
            &["cpu", "memory", "pids"],
        )?;

        let cgroup_type = std::fs::read_to_string(root.join("cgroup.type"))?;
        if cgroup_type.trim() != "domain" {
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                "renderer cgroup delegation root must be a domain cgroup",
            ));
        }

        let processes = std::fs::read_to_string(root.join("cgroup.procs"))?;
        if !processes.trim().is_empty() {
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                "renderer cgroup delegation root must contain no processes",
            ));
        }

        let parallelism = std::thread::available_parallelism()
            .map_err(|error| {
                io::Error::other(format!("cannot determine available CPU capacity: {error}"))
            })?
            .get();
        let quota = renderer_cpu_quota(parallelism)?;

        let mut directory = None;
        for _ in 0..64 {
            let id = NEXT_RENDERER_CGROUP_ID.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
            let candidate = root.join(format!("katz-renderer-{}-{id}", std::process::id()));

            match std::fs::create_dir(&candidate) {
                Ok(()) => {
                    directory = Some(candidate);
                    break;
                }
                Err(error) if error.kind() == io::ErrorKind::AlreadyExists => continue,
                Err(error) => return Err(error),
            }
        }

        let directory = directory.ok_or_else(|| {
            io::Error::new(
                io::ErrorKind::AlreadyExists,
                "could not allocate a unique renderer cgroup directory",
            )
        })?;

        let mut group = Self {
            directory: Some(directory),
            procs_fd: None,
        };

        let setup = (|| {
            std::fs::write(
                group.directory()?.join("memory.max"),
                format!("{RENDERER_MEMORY_LIMIT_BYTES}\n"),
            )?;
            std::fs::write(
                group.directory()?.join("cpu.max"),
                format!("{quota} {CGROUP_CPU_PERIOD_US}\n"),
            )?;
            std::fs::write(
                group.directory()?.join("pids.max"),
                format!("{RENDERER_TASK_LIMIT}\n"),
            )?;

            use std::os::unix::fs::OpenOptionsExt;
            let file = std::fs::OpenOptions::new()
                .write(true)
                .custom_flags(libc::O_CLOEXEC)
                .open(group.directory()?.join("cgroup.procs"))?;
            group.procs_fd = Some(file.into());

            Ok::<(), io::Error>(())
        })();

        if let Err(error) = setup {
            let _ = group.cleanup();
            return Err(error);
        }

        Ok(group)
    }

    fn directory(&self) -> io::Result<&Path> {
        self.directory.as_deref().ok_or_else(|| {
            io::Error::new(
                io::ErrorKind::NotFound,
                "renderer cgroup has already been removed",
            )
        })
    }

    fn procs_raw_fd(&self) -> io::Result<libc::c_int> {
        self.procs_fd
            .as_ref()
            .map(AsRawFd::as_raw_fd)
            .ok_or_else(|| {
                io::Error::new(
                    io::ErrorKind::NotFound,
                    "renderer cgroup process file is not open",
                )
            })
    }

    pub(super) fn cleanup(&mut self) -> io::Result<()> {
        // Close the parent-held cgroup.procs descriptor before removing the
        // directory. The renderer must already have exited.
        self.procs_fd.take();

        let Some(directory) = self.directory.take() else {
            return Ok(());
        };

        match std::fs::remove_dir(&directory) {
            Ok(()) => Ok(()),
            Err(error) if error.kind() == io::ErrorKind::NotFound => Ok(()),
            Err(error) => {
                self.directory = Some(directory);
                Err(error)
            }
        }
    }

    #[cfg(test)]
    fn path_for_test(&self) -> &Path {
        self.directory.as_deref().expect("cgroup directory exists")
    }
}

impl Drop for RendererCgroup {
    fn drop(&mut self) {
        let _ = self.cleanup();
    }
}

fn ensure_cgroup2_filesystem(path: &Path) -> io::Result<()> {
    let path = CString::new(path.as_os_str().as_bytes())
        .map_err(|_| io::Error::new(io::ErrorKind::InvalidInput, "invalid cgroup path"))?;

    let mut information = std::mem::MaybeUninit::<libc::statfs>::zeroed();
    let result = unsafe { libc::statfs(path.as_ptr(), information.as_mut_ptr()) };
    if result != 0 {
        return Err(io::Error::last_os_error());
    }

    let information = unsafe { information.assume_init() };
    if information.f_type as u64 != CGROUP2_SUPER_MAGIC {
        return Err(io::Error::new(
            io::ErrorKind::Unsupported,
            "renderer delegation root is not on a cgroup v2 filesystem",
        ));
    }

    Ok(())
}

fn require_cgroup_controllers(path: &Path, required: &[&str]) -> io::Result<()> {
    let contents = std::fs::read_to_string(path)?;
    for controller in required {
        if !contents
            .split_whitespace()
            .any(|entry| entry == *controller)
        {
            return Err(io::Error::new(
                io::ErrorKind::Unsupported,
                format!("renderer cgroup delegation requires the {controller} controller"),
            ));
        }
    }
    Ok(())
}

fn renderer_cpu_quota(parallelism: usize) -> io::Result<u64> {
    let parallelism = u64::try_from(parallelism)
        .map_err(|_| io::Error::other("CPU parallelism does not fit in u64"))?;

    if parallelism == 0 {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            "CPU parallelism must be greater than zero",
        ));
    }

    CGROUP_CPU_PERIOD_US
        .checked_mul(CGROUP_CPU_RATE_PERCENT)
        .and_then(|quota| quota.checked_mul(parallelism))
        .map(|quota| quota / 100)
        .ok_or_else(|| io::Error::other("renderer CPU quota overflow"))
}

fn attach_current_process_to_cgroup(fd: libc::c_int) -> io::Result<()> {
    // This function runs in the pre-exec child. Build the PID line using a
    // stack buffer and direct syscalls rather than allocating a String.
    let mut buffer = [0u8; 32];
    let mut cursor = buffer.len();

    cursor -= 1;
    buffer[cursor] = b'\n';

    let mut pid = unsafe { libc::getpid() } as u32;
    loop {
        cursor -= 1;
        buffer[cursor] = b'0' + (pid % 10) as u8;
        pid /= 10;
        if pid == 0 {
            break;
        }
    }

    let bytes = &buffer[cursor..];
    let mut offset = 0usize;

    while offset < bytes.len() {
        let result =
            unsafe { libc::write(fd, bytes[offset..].as_ptr().cast(), bytes.len() - offset) };

        if result > 0 {
            offset += result as usize;
            continue;
        }

        if result < 0 {
            let error = io::Error::last_os_error();
            if error.raw_os_error() == Some(libc::EINTR) {
                continue;
            }
            return Err(error);
        }

        return Err(io::Error::new(
            io::ErrorKind::WriteZero,
            "failed to attach renderer to cgroup",
        ));
    }

    Ok(())
}

fn renderer_credentials_are_unprivileged(
    real_uid: libc::uid_t,
    effective_uid: libc::uid_t,
    saved_uid: libc::uid_t,
    capabilities: &[LinuxCapabilityData; 2],
) -> bool {
    real_uid != 0
        && real_uid == effective_uid
        && real_uid == saved_uid
        && capabilities
            .iter()
            .all(|entry| entry.effective == 0 && entry.permitted == 0 && entry.inheritable == 0)
}

/// Validate the browser identity before invoking the setuid ID-map helpers.
fn renderer_launcher_identity() -> io::Result<(libc::uid_t, libc::gid_t)> {
    let mut real_uid: libc::uid_t = 0;
    let mut effective_uid: libc::uid_t = 0;
    let mut saved_uid: libc::uid_t = 0;
    let uid_result = unsafe {
        libc::syscall(
            libc::SYS_getresuid,
            &mut real_uid as *mut libc::uid_t,
            &mut effective_uid as *mut libc::uid_t,
            &mut saved_uid as *mut libc::uid_t,
        )
    };
    if uid_result < 0 {
        return Err(io::Error::last_os_error());
    }

    let mut real_gid: libc::gid_t = 0;
    let mut effective_gid: libc::gid_t = 0;
    let mut saved_gid: libc::gid_t = 0;
    let gid_result = unsafe {
        libc::syscall(
            libc::SYS_getresgid,
            &mut real_gid as *mut libc::gid_t,
            &mut effective_gid as *mut libc::gid_t,
            &mut saved_gid as *mut libc::gid_t,
        )
    };
    if gid_result < 0 {
        return Err(io::Error::last_os_error());
    }

    let mut header = LinuxCapabilityHeader {
        version: LINUX_CAPABILITY_VERSION_3,
        pid: 0,
    };
    let mut capabilities = [LinuxCapabilityData::default(); 2];
    let cap_result = unsafe {
        libc::syscall(
            libc::SYS_capget,
            &mut header as *mut LinuxCapabilityHeader,
            capabilities.as_mut_ptr(),
        )
    };
    if cap_result < 0 {
        return Err(io::Error::last_os_error());
    }

    if !renderer_credentials_are_unprivileged(real_uid, effective_uid, saved_uid, &capabilities)
        || real_gid == 0
        || real_gid != effective_gid
        || real_gid != saved_gid
    {
        return Err(io::Error::from_raw_os_error(libc::EPERM));
    }

    let no_new_privs = unsafe { libc::prctl(PR_GET_NO_NEW_PRIVS, 0, 0, 0, 0) };
    if no_new_privs < 0 {
        return Err(io::Error::last_os_error());
    }
    if no_new_privs != 0 {
        return Err(io::Error::from_raw_os_error(libc::EPERM));
    }

    Ok((real_uid, real_gid))
}

fn trusted_directory_metadata_is_safe(metadata: &std::fs::Metadata, expected_uid: u32) -> bool {
    use std::os::unix::fs::{MetadataExt, PermissionsExt};

    metadata.is_dir()
        && metadata.uid() == expected_uid
        && metadata.permissions().mode() & 0o022 == 0
}

fn trusted_executable_metadata_is_safe(
    metadata: &std::fs::Metadata,
    expected_uid: u32,
    require_setuid_root: bool,
) -> bool {
    use std::os::unix::fs::{MetadataExt, PermissionsExt};

    let mode = metadata.permissions().mode();

    metadata.is_file()
        && metadata.uid() == expected_uid
        && mode & 0o022 == 0
        && mode & 0o111 != 0
        && (!require_setuid_root || mode & 0o4000 != 0)
}

/// Validate every directory from the executable's parent up to the root.
fn validate_trusted_directory_chain(path: &Path) -> io::Result<()> {
    let canonical = std::fs::canonicalize(path)?;
    let mut current = Some(canonical.as_path());

    while let Some(directory) = current {
        let metadata = std::fs::metadata(directory)?;

        if !trusted_directory_metadata_is_safe(&metadata, 0) {
            return Err(io::Error::new(
                io::ErrorKind::PermissionDenied,
                format!(
                    "renderer tool path contains an untrusted directory: {}",
                    directory.display()
                ),
            ));
        }

        if directory == Path::new("/") {
            break;
        }

        current = directory.parent();
    }

    Ok(())
}

/// Resolve a trusted root-owned system executable without consulting PATH.
fn trusted_system_executable(
    name: &str,
    require_setuid_root: bool,
) -> io::Result<std::path::PathBuf> {
    for directory in ["/usr/bin", "/bin"] {
        let candidate = Path::new(directory).join(name);

        match std::fs::metadata(&candidate) {
            Ok(_) => {
                let canonical = std::fs::canonicalize(&candidate)?;
                let metadata = std::fs::metadata(&canonical)?;

                if !trusted_executable_metadata_is_safe(&metadata, 0, require_setuid_root) {
                    return Err(io::Error::new(
                        io::ErrorKind::PermissionDenied,
                        format!(
                            "renderer tool is not a trusted executable: {}",
                            canonical.display()
                        ),
                    ));
                }

                let parent = canonical.parent().ok_or_else(|| {
                    io::Error::new(
                        io::ErrorKind::InvalidData,
                        "renderer executable has no parent directory",
                    )
                })?;

                validate_trusted_directory_chain(parent)?;
                return Ok(canonical);
            }
            Err(error) if error.kind() == io::ErrorKind::NotFound => continue,
            Err(error) => return Err(error),
        }
    }

    Err(io::Error::new(
        io::ErrorKind::NotFound,
        format!("required trusted Linux renderer tool is unavailable: {name}"),
    ))
}

fn parse_proc_id_map(contents: &str) -> io::Result<Vec<(u64, u64, u64)>> {
    let mut mappings = Vec::new();

    for line in contents.lines() {
        let fields: Vec<_> = line.split_whitespace().collect();
        if fields.len() != 3 {
            return Err(io::Error::new(
                io::ErrorKind::InvalidData,
                "invalid renderer user-namespace ID map",
            ));
        }

        let namespace_start = fields[0].parse::<u64>().map_err(|_| {
            io::Error::new(io::ErrorKind::InvalidData, "invalid namespace ID mapping")
        })?;
        let host_start = fields[1]
            .parse::<u64>()
            .map_err(|_| io::Error::new(io::ErrorKind::InvalidData, "invalid host ID mapping"))?;
        let count = fields[2]
            .parse::<u64>()
            .map_err(|_| io::Error::new(io::ErrorKind::InvalidData, "invalid ID mapping length"))?;

        if count == 0 || host_start.checked_add(count).is_none() {
            return Err(io::Error::new(
                io::ErrorKind::InvalidData,
                "invalid renderer user-namespace ID range",
            ));
        }

        mappings.push((namespace_start, host_start, count));
    }

    if mappings.is_empty() {
        return Err(io::Error::new(
            io::ErrorKind::InvalidData,
            "renderer user-namespace ID map is empty",
        ));
    }

    Ok(mappings)
}

fn proc_status_value<'a>(contents: &'a str, field: &str) -> io::Result<&'a str> {
    contents
        .lines()
        .find_map(|line| line.strip_prefix(field))
        .map(str::trim)
        .ok_or_else(|| {
            io::Error::new(
                io::ErrorKind::InvalidData,
                format!("renderer process status is missing {field}"),
            )
        })
}

/// Verify the namespace and privilege transition before any renderer IPC hello.
fn ensure_renderer_namespace_credentials() -> io::Result<()> {
    let expected_host_uid = std::env::var(RENDERER_HOST_UID_ENV)
        .map_err(|_| io::Error::from_raw_os_error(libc::EPERM))?
        .parse::<u64>()
        .map_err(|_| io::Error::from_raw_os_error(libc::EPERM))?;
    let expected_host_gid = std::env::var(RENDERER_HOST_GID_ENV)
        .map_err(|_| io::Error::from_raw_os_error(libc::EPERM))?
        .parse::<u64>()
        .map_err(|_| io::Error::from_raw_os_error(libc::EPERM))?;

    let mut real_uid: libc::uid_t = 0;
    let mut effective_uid: libc::uid_t = 0;
    let mut saved_uid: libc::uid_t = 0;
    let uid_result = unsafe {
        libc::syscall(
            libc::SYS_getresuid,
            &mut real_uid as *mut libc::uid_t,
            &mut effective_uid as *mut libc::uid_t,
            &mut saved_uid as *mut libc::uid_t,
        )
    };
    if uid_result < 0 {
        return Err(io::Error::last_os_error());
    }

    let mut real_gid: libc::gid_t = 0;
    let mut effective_gid: libc::gid_t = 0;
    let mut saved_gid: libc::gid_t = 0;
    let gid_result = unsafe {
        libc::syscall(
            libc::SYS_getresgid,
            &mut real_gid as *mut libc::gid_t,
            &mut effective_gid as *mut libc::gid_t,
            &mut saved_gid as *mut libc::gid_t,
        )
    };
    if gid_result < 0 {
        return Err(io::Error::last_os_error());
    }

    if (real_uid, effective_uid, saved_uid) != (0, 0, 0)
        || (real_gid, effective_gid, saved_gid) != (0, 0, 0)
        || expected_host_uid == 0
        || expected_host_gid == 0
    {
        return Err(io::Error::from_raw_os_error(libc::EPERM));
    }

    let uid_map = std::fs::read_to_string("/proc/self/uid_map")?;
    let uid_mappings = parse_proc_id_map(&uid_map)?;
    if uid_mappings.as_slice() != [(0, expected_host_uid, 1)] {
        return Err(io::Error::from_raw_os_error(libc::EPERM));
    }

    let gid_map = std::fs::read_to_string("/proc/self/gid_map")?;
    let gid_mappings = parse_proc_id_map(&gid_map)?;
    if gid_mappings.len() != 1 {
        return Err(io::Error::from_raw_os_error(libc::EPERM));
    }
    let (namespace_gid, host_gid, gid_count) = gid_mappings[0];
    let host_gid_end = host_gid
        .checked_add(gid_count)
        .ok_or_else(|| io::Error::from_raw_os_error(libc::EPERM))?;
    if namespace_gid != 0
        || host_gid == 0
        || expected_host_gid >= host_gid && expected_host_gid < host_gid_end
    {
        return Err(io::Error::from_raw_os_error(libc::EPERM));
    }

    if std::fs::read_to_string("/proc/self/setgroups")?.trim() != "allow" {
        return Err(io::Error::from_raw_os_error(libc::EPERM));
    }

    let group_count = unsafe { libc::getgroups(0, std::ptr::null_mut()) };
    if group_count < 0 {
        return Err(io::Error::last_os_error());
    }
    if group_count != 0 {
        return Err(io::Error::from_raw_os_error(libc::EPERM));
    }

    let mut header = LinuxCapabilityHeader {
        version: LINUX_CAPABILITY_VERSION_3,
        pid: 0,
    };
    let mut capabilities = [LinuxCapabilityData::default(); 2];
    let cap_result = unsafe {
        libc::syscall(
            libc::SYS_capget,
            &mut header as *mut LinuxCapabilityHeader,
            capabilities.as_mut_ptr(),
        )
    };
    if cap_result < 0 {
        return Err(io::Error::last_os_error());
    }
    if capabilities
        .iter()
        .any(|entry| entry.effective != 0 || entry.permitted != 0 || entry.inheritable != 0)
    {
        return Err(io::Error::from_raw_os_error(libc::EPERM));
    }

    let status = std::fs::read_to_string("/proc/self/status")?;
    for field in ["CapInh:", "CapPrm:", "CapEff:", "CapBnd:", "CapAmb:"] {
        let value = u64::from_str_radix(proc_status_value(&status, field)?, 16)
            .map_err(|_| io::Error::new(io::ErrorKind::InvalidData, "invalid capability status"))?;
        if value != 0 {
            return Err(io::Error::from_raw_os_error(libc::EPERM));
        }
    }

    let no_new_privs = proc_status_value(&status, "NoNewPrivs:")?
        .parse::<u32>()
        .map_err(|_| io::Error::new(io::ErrorKind::InvalidData, "invalid NoNewPrivs status"))?;
    if no_new_privs != 1 {
        return Err(io::Error::from_raw_os_error(libc::EPERM));
    }

    let securebits = unsafe { libc::prctl(PR_GET_SECUREBITS, 0, 0, 0, 0) };
    if securebits < 0 {
        return Err(io::Error::last_os_error());
    }
    let required_securebits = SECBIT_NOROOT | SECBIT_NOROOT_LOCKED;
    if securebits as libc::c_int & required_securebits != required_securebits {
        return Err(io::Error::from_raw_os_error(libc::EPERM));
    }

    Ok(())
}

fn set_limit(resource: u32, value: u64) -> io::Result<()> {
    let limit = libc::rlimit {
        rlim_cur: value as libc::rlim_t,
        rlim_max: value as libc::rlim_t,
    };

    let result = unsafe { libc::setrlimit(resource, &limit) };
    if result != 0 {
        return Err(io::Error::last_os_error());
    }

    Ok(())
}

/// Require the renderer process to contain exactly one thread.
///
/// This protects both the legacy Landlock path and the current per-thread
/// seccomp installation. Fail closed if procfs cannot verify the count.
fn ensure_single_threaded_process() -> io::Result<()> {
    let tasks = std::fs::read_dir("/proc/self/task")?;
    let mut count = 0usize;

    for task in tasks {
        task?;
        count += 1;

        if count > 1 {
            return Err(io::Error::from_raw_os_error(libc::EBUSY));
        }
    }

    if count != 1 {
        return Err(io::Error::from_raw_os_error(libc::ESRCH));
    }

    Ok(())
}

fn landlock_restrict_self_flags(abi: libc::c_long) -> u32 {
    if abi >= 8 {
        LANDLOCK_RESTRICT_SELF_TSYNC
    } else {
        0
    }
}

// Landlock ABI 6 added IPC scope restrictions.
// Landlock ABI 8 added thread-synchronized ruleset enforcement.
const LANDLOCK_RESTRICT_SELF_TSYNC: u32 = 1 << 0;
const LANDLOCK_SCOPE_ABSTRACT_UNIX_SOCKET: u64 = 1 << 0;
const LANDLOCK_SCOPE_SIGNAL: u64 = 1 << 1;

#[repr(C)]
struct RulesetAttr {
    handled_access_fs: u64,
    handled_access_net: u64,
    scoped: u64,
}

#[repr(C)]
struct PathBeneathAttr {
    allowed_access: u64,
    parent_fd: libc::c_int,
    reserved: u32,
}

fn add_read_rule(ruleset: &OwnedFd, path: &Path) -> io::Result<()> {
    let path = CString::new(path.as_os_str().as_bytes())
        .map_err(|_| io::Error::new(io::ErrorKind::InvalidInput, "invalid path"))?;

    let raw = unsafe { libc::open(path.as_ptr(), libc::O_PATH | libc::O_CLOEXEC) };
    if raw < 0 {
        return Err(io::Error::last_os_error());
    }

    let directory = unsafe { OwnedFd::from_raw_fd(raw) };
    let rule = PathBeneathAttr {
        allowed_access: (1 << 2) | (1 << 3),
        parent_fd: directory.as_raw_fd(),
        reserved: 0,
    };

    let result = unsafe {
        libc::syscall(
            libc::SYS_landlock_add_rule,
            ruleset.as_raw_fd(),
            1u32,
            &rule,
            0u32,
        )
    };

    if result < 0 {
        return Err(io::Error::last_os_error());
    }

    Ok(())
}

fn apply_landlock() -> io::Result<()> {
    let abi = unsafe {
        libc::syscall(
            libc::SYS_landlock_create_ruleset,
            std::ptr::null::<RulesetAttr>(),
            0usize,
            1u32,
        )
    };

    if abi < 1 {
        return Err(io::Error::last_os_error());
    }

    let mut handled = (1u64 << 0)
        | (1u64 << 1)
        | (1u64 << 2)
        | (1u64 << 3)
        | (1u64 << 4)
        | (1u64 << 5)
        | (1u64 << 6)
        | (1u64 << 7)
        | (1u64 << 8)
        | (1u64 << 9)
        | (1u64 << 10)
        | (1u64 << 11)
        | (1u64 << 12);

    if abi >= 2 {
        handled |= 1 << 13;
    }
    if abi >= 3 {
        handled |= 1 << 14;
    }
    if abi >= 5 {
        handled |= 1 << 15;
    }

    // ABI 4 added handled_access_net; ABI 6 added scoped.
    // Pass only the structure prefix supported by the running kernel.
    let scoped = if abi >= 6 {
        LANDLOCK_SCOPE_ABSTRACT_UNIX_SOCKET | LANDLOCK_SCOPE_SIGNAL
    } else {
        0
    };

    let attr = RulesetAttr {
        handled_access_fs: handled,
        handled_access_net: 0,
        scoped,
    };

    let attr_size = if abi >= 6 {
        size_of::<RulesetAttr>()
    } else if abi >= 4 {
        size_of::<u64>() * 2
    } else {
        size_of::<u64>()
    };

    let raw = unsafe { libc::syscall(libc::SYS_landlock_create_ruleset, &attr, attr_size, 0u32) };

    if raw < 0 {
        return Err(io::Error::last_os_error());
    }

    let ruleset = unsafe { OwnedFd::from_raw_fd(raw as libc::c_int) };

    add_read_rule(&ruleset, Path::new("/usr"))?;

    if Path::new("/etc/fonts").is_dir() {
        add_read_rule(&ruleset, Path::new("/etc/fonts"))?;
    }

    // PR_SET_NO_NEW_PRIVS.
    if unsafe { libc::prctl(38, 1, 0, 0, 0) } != 0 {
        return Err(io::Error::last_os_error());
    }

    let result = unsafe {
        libc::syscall(
            libc::SYS_landlock_restrict_self,
            ruleset.as_raw_fd(),
            landlock_restrict_self_flags(abi),
        )
    };

    if result < 0 {
        return Err(io::Error::last_os_error());
    }

    Ok(())
}

#[repr(C)]
struct SockFilter {
    code: u16,
    jt: u8,
    jf: u8,
    k: u32,
}

#[repr(C)]
struct SockFprog {
    len: u16,
    filter: *mut SockFilter,
}

#[cfg(target_arch = "x86_64")]
const AUDIT_ARCH: u32 = 0xC000_003E;
#[cfg(target_arch = "aarch64")]
const AUDIT_ARCH: u32 = 0xC000_00B7;

fn renderer_thread_clone_flag_masks() -> (u32, u32) {
    // Required by the conventional Linux pthread creation path.
    let required = (libc::CLONE_VM
        | libc::CLONE_FS
        | libc::CLONE_FILES
        | libc::CLONE_SIGHAND
        | libc::CLONE_THREAD
        | libc::CLONE_SYSVSEM
        | libc::CLONE_SETTLS
        | libc::CLONE_PARENT_SETTID
        | libc::CLONE_CHILD_CLEARTID) as u32;

    // Some threading-library implementations also request CHILD_SETTID.
    let allowed = required | libc::CLONE_CHILD_SETTID as u32;
    (required, allowed)
}

fn install_seccomp_filter() -> io::Result<()> {
    #[cfg(not(any(target_arch = "x86_64", target_arch = "aarch64")))]
    {
        return Err(io::Error::new(
            io::ErrorKind::Unsupported,
            "seccomp policy unsupported on this architecture",
        ));
    }

    #[cfg(any(target_arch = "x86_64", target_arch = "aarch64"))]
    {
        const LD_W_ABS: u16 = 0x20;
        const JMP_JEQ_K: u16 = 0x15;
        const JMP_JSET_K: u16 = 0x45;
        const RET_K: u16 = 0x06;
        const RET_KILL: u32 = 0x8000_0000;
        const RET_ERRNO: u32 = 0x0005_0000;
        const RET_ALLOW: u32 = 0x7FFF_0000;

        let mut filter = vec![
            SockFilter {
                code: LD_W_ABS,
                jt: 0,
                jf: 0,
                k: 4,
            },
            SockFilter {
                code: JMP_JEQ_K,
                jt: 1,
                jf: 0,
                k: AUDIT_ARCH,
            },
            SockFilter {
                code: RET_K,
                jt: 0,
                jf: 0,
                k: RET_KILL,
            },
            SockFilter {
                code: LD_W_ABS,
                jt: 0,
                jf: 0,
                k: 0,
            },
        ];

        #[cfg(target_arch = "x86_64")]
        {
            // Reject the x32 syscall ABI to prevent a syscall-number bypass.
            filter.push(SockFilter {
                code: 0x45,
                jt: 0,
                jf: 1,
                k: 0x4000_0000,
            });
            filter.push(SockFilter {
                code: RET_K,
                jt: 0,
                jf: 0,
                k: RET_KILL,
            });
        }

        let mut denied = vec![
            libc::SYS_socket,
            libc::SYS_socketpair,
            libc::SYS_connect,
            libc::SYS_bind,
            libc::SYS_listen,
            libc::SYS_accept,
            libc::SYS_accept4,
            libc::SYS_sendto,
            libc::SYS_recvfrom,
            libc::SYS_sendmsg,
            libc::SYS_recvmsg,
            libc::SYS_sendmmsg,
            libc::SYS_recvmmsg,
            libc::SYS_getsockopt,
            libc::SYS_setsockopt,
            libc::SYS_getsockname,
            libc::SYS_getpeername,
            libc::SYS_shutdown,
            // Prevent starting another executable or inspecting other processes.
            libc::SYS_execve,
            libc::SYS_execveat,
            libc::SYS_ptrace,
            libc::SYS_process_vm_readv,
            libc::SYS_process_vm_writev,
            libc::SYS_kcmp,
            // Prevent namespace, mount, and kernel-interface escapes.
            libc::SYS_mount,
            libc::SYS_umount2,
            libc::SYS_pivot_root,
            libc::SYS_chroot,
            libc::SYS_unshare,
            libc::SYS_setns,
            // Deny the newer file-descriptor-based mount API as well as
            // the legacy mount and umount operations above.
            libc::SYS_open_tree,
            libc::SYS_move_mount,
            libc::SYS_fsopen,
            libc::SYS_fsconfig,
            libc::SYS_fsmount,
            libc::SYS_fspick,
            libc::SYS_mount_setattr,
            SYS_OPEN_TREE_ATTR,
            libc::SYS_bpf,
            libc::SYS_perf_event_open,
            // Deny all three userspace kernel-keyring management syscalls.
            libc::SYS_add_key,
            libc::SYS_request_key,
            libc::SYS_keyctl,
            libc::SYS_userfaultfd,
            libc::SYS_open_by_handle_at,
            // io_uring can submit network operations without socket syscalls.
            libc::SYS_io_uring_setup,
            libc::SYS_io_uring_enter,
            libc::SYS_io_uring_register,
            // Prevent module, power, and swap-management operations.
            libc::SYS_init_module,
            libc::SYS_finit_module,
            libc::SYS_delete_module,
            libc::SYS_reboot,
            libc::SYS_swapon,
            libc::SYS_swapoff,
            // Prevent obtaining or using process file-descriptor handles.
            libc::SYS_pidfd_open,
            libc::SYS_pidfd_getfd,
            libc::SYS_pidfd_send_signal,
            // The renderer shares the browser user's credentials. Prevent it
            // from signalling the browser or other same-user processes.
            libc::SYS_kill,
            libc::SYS_tkill,
            libc::SYS_tgkill,
            libc::SYS_rt_sigqueueinfo,
            libc::SYS_rt_tgsigqueueinfo,
        ];

        denied.extend(
            FILE_METADATA_MUTATION_SYSCALLS
                .iter()
                .map(|(_, syscall)| *syscall),
        );

        #[cfg(target_arch = "x86_64")]
        denied.extend([libc::SYS_fork, libc::SYS_vfork]);

        for syscall in denied {
            filter.push(SockFilter {
                code: JMP_JEQ_K,
                jt: 0,
                jf: 1,
                k: syscall as u32,
            });
            filter.push(SockFilter {
                code: RET_K,
                jt: 0,
                jf: 0,
                k: RET_ERRNO | libc::EPERM as u32,
            });
        }

        // Ask libc to fall back from clone3 to clone. The latter is
        // filtered below so only threads in this process can be created.
        filter.push(SockFilter {
            code: JMP_JEQ_K,
            jt: 0,
            jf: 1,
            k: libc::SYS_clone3 as u32,
        });
        filter.push(SockFilter {
            code: RET_K,
            jt: 0,
            jf: 0,
            k: RET_ERRNO | libc::ENOSYS as u32,
        });

        // clone() receives a 64-bit flags argument at args[0].
        // Permit only the pthread flags required for ordinary thread creation.
        // Reject nonzero upper bits, exit-signal bits, missing required flags,
        // and every flag outside the explicit allowlist.
        const ALU_AND_K: u16 = 0x54;

        let (required_clone_flags, allowed_clone_flags) = renderer_thread_clone_flag_masks();

        let clone_filter = [
            // Reject flags outside the low 32 bits.
            SockFilter {
                code: LD_W_ABS,
                jt: 0,
                jf: 0,
                k: 20,
            },
            SockFilter {
                code: JMP_JEQ_K,
                jt: 1,
                jf: 0,
                k: 0,
            },
            SockFilter {
                code: RET_K,
                jt: 0,
                jf: 0,
                k: RET_ERRNO | libc::EPERM as u32,
            },
            // Load the low 32 bits and reject every unapproved flag.
            SockFilter {
                code: LD_W_ABS,
                jt: 0,
                jf: 0,
                k: 16,
            },
            SockFilter {
                code: JMP_JSET_K,
                jt: 0,
                jf: 1,
                k: !allowed_clone_flags,
            },
            SockFilter {
                code: RET_K,
                jt: 0,
                jf: 0,
                k: RET_ERRNO | libc::EPERM as u32,
            },
            // Require every flag needed by the pthread implementation.
            SockFilter {
                code: ALU_AND_K,
                jt: 0,
                jf: 0,
                k: required_clone_flags,
            },
            SockFilter {
                code: JMP_JEQ_K,
                jt: 1,
                jf: 0,
                k: required_clone_flags,
            },
            SockFilter {
                code: RET_K,
                jt: 0,
                jf: 0,
                k: RET_ERRNO | libc::EPERM as u32,
            },
        ];

        filter.push(SockFilter {
            code: JMP_JEQ_K,
            jt: 0,
            jf: clone_filter.len() as u8,
            k: libc::SYS_clone as u32,
        });
        filter.extend(clone_filter);

        filter.push(SockFilter {
            code: RET_K,
            jt: 0,
            jf: 0,
            k: RET_ALLOW,
        });

        let len = u16::try_from(filter.len())
            .map_err(|_| io::Error::other("seccomp filter is too large"))?;

        let program = SockFprog {
            len,
            filter: filter.as_mut_ptr(),
        };

        // PR_SET_NO_NEW_PRIVS must precede unprivileged seccomp installation.
        if unsafe { libc::prctl(38, 1, 0, 0, 0) } != 0 {
            return Err(io::Error::last_os_error());
        }

        // Install the filter across every existing thread in this process.
        // SECCOMP_SET_MODE_FILTER = 1; SECCOMP_FILTER_FLAG_TSYNC = 1.
        let result =
            unsafe { libc::syscall(libc::SYS_seccomp, 1u32, 1u32, &program as *const SockFprog) };

        if result < 0 {
            return Err(io::Error::last_os_error());
        }

        // Without TSYNC_ESRCH, the kernel returns the TID of a thread that
        // could not be synchronized. Treat that as a sandbox failure.
        if result > 0 {
            return Err(io::Error::other(format!(
                "seccomp TSYNC could not synchronize thread {result}"
            )));
        }

        Ok(())
    }
}

/// Build a Linux renderer command that enters a dedicated user namespace.
///
/// The process keeps the browser's host UID, maps its namespace primary GID
/// to a delegated subordinate GID, clears supplementary groups, drops every
/// capability, and sets no_new_privs before executing the renderer binary.
/// No supervisor process is created: unshare, setpriv, and the renderer exec
/// in place, preserving the PID owned by the browser's Child handle.
pub(super) fn renderer_command(
    executable: &Path,
    renderer_args: &[&str],
    cgroup: Option<&RendererCgroup>,
) -> io::Result<std::process::Command> {
    let (host_uid, host_gid) = renderer_launcher_identity()?;

    let unshare = trusted_system_executable("unshare", false)?;
    let setpriv = trusted_system_executable("setpriv", false)?;
    let _newuidmap = trusted_system_executable("newuidmap", true)?;
    let _newgidmap = trusted_system_executable("newgidmap", true)?;

    let mut command = std::process::Command::new(unshare);
    command
        .env_clear()
        .env("PATH", RENDERER_TOOL_PATH)
        .env(RENDERER_HOST_UID_ENV, host_uid.to_string())
        .env(RENDERER_HOST_GID_ENV, host_gid.to_string())
        .arg("--user")
        .arg(format!("--map-users=0:{host_uid}:1"))
        .arg("--map-groups=auto")
        .arg("--setgroups=allow")
        .arg("--")
        .arg(setpriv)
        .args([
            "--clear-groups",
            "--regid=0",
            "--reuid=0",
            "--inh-caps=-all",
            "--ambient-caps=-all",
            "--bounding-set=-all",
            "--securebits=+noroot,+noroot_locked",
            "--no-new-privs",
            "--",
        ])
        .arg(executable)
        .args(renderer_args);

    configure_renderer_pre_exec(&mut command, cgroup, host_uid, host_gid)?;
    Ok(command)
}

fn configure_renderer_pre_exec(
    command: &mut std::process::Command,
    cgroup: Option<&RendererCgroup>,
    expected_host_uid: libc::uid_t,
    expected_host_gid: libc::gid_t,
) -> io::Result<()> {
    use std::os::unix::process::CommandExt;

    let cgroup_fd = cgroup.map(RendererCgroup::procs_raw_fd).transpose()?;

    // Do not set no_new_privs here: unshare must execute newuidmap/newgidmap
    // before setpriv performs the final capability drop and sets no_new_privs.
    unsafe {
        command.pre_exec(move || {
            if renderer_launcher_identity()? != (expected_host_uid, expected_host_gid) {
                return Err(io::Error::from_raw_os_error(libc::EPERM));
            }

            // Attach before namespace creation while the delegated cgroup
            // descriptor is available under the browser's original identity.
            if let Some(fd) = cgroup_fd {
                attach_current_process_to_cgroup(fd)?;
            }

            // Keep stdio for IPC and close all other inherited descriptors
            // on the first exec (unshare). Rust's exec-error pipe stays open.
            let result = libc::syscall(libc::SYS_close_range, 3u32, u32::MAX, 1u32 << 2);
            if result < 0 {
                return Err(io::Error::last_os_error());
            }

            Ok(())
        });
    }

    Ok(())
}

fn close_inherited_file_descriptors() -> io::Result<()> {
    // Keep only stdin, stdout, and stderr. Require close_range instead of
    // silently continuing with unknown inherited capabilities.
    let result = unsafe { libc::syscall(libc::SYS_close_range, 3u32, u32::MAX, 0u32) };

    if result < 0 {
        return Err(io::Error::last_os_error());
    }

    Ok(())
}

pub(super) fn apply_renderer_sandbox() -> io::Result<()> {
    // Validate the process and its complete privilege transition before
    // installing filesystem or syscall restrictions.
    ensure_single_threaded_process()?;
    ensure_renderer_namespace_credentials()?;
    apply_renderer_sandbox_inner()
}

// Kept private for unit tests: Rust's test harness is itself multithreaded.
// Production renderer entry points must always use apply_renderer_sandbox().
fn apply_renderer_sandbox_inner() -> io::Result<()> {
    close_inherited_file_descriptors()?;
    set_limit(libc::RLIMIT_AS, ADDRESS_SPACE_LIMIT)?;
    set_limit(libc::RLIMIT_NOFILE, OPEN_FILE_LIMIT)?;
    set_limit(libc::RLIMIT_CORE, 0)?;
    apply_landlock()?;
    install_seccomp_filter()?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::os::unix::fs::MetadataExt;
    use std::process::Command;

    #[test]
    fn trusted_directory_metadata_rejects_writable_directories() {
        let system_bin = std::fs::metadata("/usr/bin").unwrap();
        assert!(
            trusted_directory_metadata_is_safe(&system_bin, 0),
            "/usr/bin should be root-owned and not group/world writable"
        );

        let temporary = std::fs::metadata(std::env::temp_dir()).unwrap();
        assert!(
            !trusted_directory_metadata_is_safe(&temporary, 0),
            "temporary directory should not qualify as a trusted system directory"
        );
    }

    #[test]
    fn trusted_directory_chain_checks_every_ancestor() {
        assert!(
            validate_trusted_directory_chain(Path::new("/usr/bin")).is_ok(),
            "standard system executable directory chain should be trusted"
        );

        let error = validate_trusted_directory_chain(&std::env::temp_dir())
            .expect_err("writable temporary directory chain must be rejected");
        assert_eq!(error.kind(), io::ErrorKind::PermissionDenied);
    }

    #[test]
    fn trusted_executable_metadata_checks_owner_and_permissions() {
        let executable = std::env::current_exe().unwrap();
        let metadata = std::fs::metadata(executable).unwrap();
        let owner = metadata.uid();

        assert!(
            trusted_executable_metadata_is_safe(&metadata, owner, false),
            "the test executable should satisfy its own ownership and mode"
        );
        assert!(
            !trusted_executable_metadata_is_safe(&metadata, owner.wrapping_add(1), false),
            "an executable with the wrong owner must be rejected"
        );
        assert!(
            !trusted_executable_metadata_is_safe(&metadata, owner, true),
            "an ordinary test executable must not satisfy the setuid requirement"
        );
    }

    // Return a fixture that the host can read specifically through group
    // permissions, not owner or "other" read permission.
    fn host_readable_group_fixture(path: &std::path::Path) -> Option<std::path::PathBuf> {
        let metadata = std::fs::metadata(path).ok()?;
        let mode = metadata.mode();

        if metadata.uid() == unsafe { libc::geteuid() } || mode & 0o040 == 0 || mode & 0o004 != 0 {
            return None;
        }

        let count = unsafe { libc::getgroups(0, std::ptr::null_mut()) };
        if count < 0 {
            return None;
        }

        let mut groups = vec![0 as libc::gid_t; count as usize];
        if count > 0 {
            let actual = unsafe { libc::getgroups(count, groups.as_mut_ptr()) };
            if actual < 0 {
                return None;
            }
            groups.truncate(actual as usize);
        }

        let effective_gid = unsafe { libc::getegid() };
        if metadata.gid() != effective_gid && !groups.contains(&metadata.gid()) {
            return None;
        }

        std::fs::File::open(path).ok()?;
        Some(path.to_path_buf())
    }

    fn read_limit(resource: u32) -> libc::rlimit {
        let mut limit = unsafe { std::mem::zeroed() };
        assert_eq!(unsafe { libc::getrlimit(resource, &mut limit) }, 0);
        limit
    }

    #[test]
    fn renderer_sandbox_rejects_multithreaded_process_before_setup() {
        let (release_tx, release_rx) = std::sync::mpsc::channel();

        let worker = std::thread::spawn(move || {
            release_rx.recv().expect("worker release signal");
        });

        let no_new_privs_before = unsafe { libc::prctl(39, 0, 0, 0, 0) };
        assert!(no_new_privs_before >= 0);

        let error = apply_renderer_sandbox().expect_err("multithreaded renderer must fail closed");

        assert_eq!(error.raw_os_error(), Some(libc::EBUSY));

        let no_new_privs_after = unsafe { libc::prctl(39, 0, 0, 0, 0) };

        assert_eq!(
            no_new_privs_after, no_new_privs_before,
            "rejection must happen before changing process restrictions"
        );

        release_tx.send(()).expect("release worker");
        worker.join().expect("worker should exit");
    }

    #[test]
    fn landlock_tsync_flag_is_selected_by_abi() {
        assert_eq!(landlock_restrict_self_flags(7), 0);
        assert_eq!(
            landlock_restrict_self_flags(8),
            LANDLOCK_RESTRICT_SELF_TSYNC
        );
        assert_eq!(
            landlock_restrict_self_flags(9),
            LANDLOCK_RESTRICT_SELF_TSYNC
        );
    }

    #[test]
    fn renderer_cgroup_cpu_quota_scales_to_eighty_percent_of_capacity() {
        assert_eq!(renderer_cpu_quota(1).unwrap(), 80_000);
        assert_eq!(renderer_cpu_quota(4).unwrap(), 320_000);
        assert_eq!(renderer_cpu_quota(8).unwrap(), 640_000);
        assert!(renderer_cpu_quota(0).is_err());
    }

    #[test]
    fn renderer_cgroup_rejects_non_cgroup2_filesystem() {
        let error = RendererCgroup::prepare_under_root(&std::env::temp_dir())
            .expect_err("ordinary temporary directory must not be accepted as cgroup v2");
        assert_eq!(error.kind(), io::ErrorKind::Unsupported);
    }

    #[test]
    #[ignore = "requires an administrator-provisioned empty cgroup v2 delegation root"]
    fn renderer_cgroup_attaches_child_and_enforces_limits() {
        const PROBE: &str = "KATZ_RENDERER_CGROUP_CHILD_PROBE";

        if std::env::var_os(PROBE).is_some() {
            let expected = std::env::var("KATZ_EXPECTED_RENDERER_CGROUP").unwrap();
            let membership = std::fs::read_to_string("/proc/self/cgroup").unwrap();
            assert!(
                membership.lines().any(|line| line.ends_with(&expected)),
                "child must start inside its renderer cgroup: {membership}"
            );
            std::thread::sleep(std::time::Duration::from_millis(900));
            return;
        }

        let root = std::env::var_os("KATZ_TEST_RENDERER_CGROUP_ROOT")
            .expect("set KATZ_TEST_RENDERER_CGROUP_ROOT to a delegated cgroup v2 root");
        let mut group = RendererCgroup::prepare_under_root(Path::new(&root)).unwrap();
        let directory = group.path_for_test().to_path_buf();

        assert_eq!(
            std::fs::read_to_string(directory.join("memory.max"))
                .unwrap()
                .trim(),
            RENDERER_MEMORY_LIMIT_BYTES.to_string()
        );

        let parallelism = std::thread::available_parallelism().unwrap().get();
        let expected_cpu = format!(
            "{} {CGROUP_CPU_PERIOD_US}",
            renderer_cpu_quota(parallelism).unwrap()
        );
        assert_eq!(
            std::fs::read_to_string(directory.join("cpu.max"))
                .unwrap()
                .trim(),
            expected_cpu
        );
        assert_eq!(
            std::fs::read_to_string(directory.join("pids.max"))
                .unwrap()
                .trim(),
            RENDERER_TASK_LIMIT.to_string()
        );

        let cgroup_name = directory.file_name().unwrap().to_string_lossy().to_string();
        let executable = std::env::current_exe().unwrap();
        let mut command = renderer_command(
            &executable,
            &[
                "--exact",
                "linux::tests::renderer_cgroup_attaches_child_and_enforces_limits",
                "--ignored",
            ],
            Some(&group),
        )
        .unwrap();
        command
            .env(PROBE, "1")
            .env("KATZ_EXPECTED_RENDERER_CGROUP", cgroup_name);
        let mut child = command.spawn().expect("cgroup child should spawn");
        let child_pid = child.id();

        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(2);
        let mut attached = false;
        while std::time::Instant::now() < deadline {
            let members =
                std::fs::read_to_string(directory.join("cgroup.procs")).unwrap_or_default();
            if members
                .lines()
                .any(|line| line.trim() == child_pid.to_string())
            {
                attached = true;
                break;
            }

            if child.try_wait().unwrap().is_some() {
                break;
            }
            std::thread::sleep(std::time::Duration::from_millis(10));
        }

        if !attached {
            let _ = child.kill();
            let _ = child.wait();
            let _ = group.cleanup();
            panic!("renderer child was not visible in its configured cgroup");
        }

        let status = child.wait().expect("cgroup child should exit");
        group
            .cleanup()
            .expect("empty renderer cgroup should be removable");
        assert!(
            status.success(),
            "cgroup child exited unsuccessfully: {status}"
        );
    }

    fn read_enforcement_counter(path: &std::path::Path, key: &str) -> u64 {
        let contents = std::fs::read_to_string(path)
            .unwrap_or_else(|error| panic!("cannot read {}: {error}", path.display()));

        contents
            .lines()
            .find_map(|line| {
                let mut fields = line.split_whitespace();
                let name = fields.next()?;
                let value = fields.next()?;
                if name == key {
                    Some(value.parse::<u64>().expect("counter must be numeric"))
                } else {
                    None
                }
            })
            .unwrap_or_else(|| panic!("counter {key} missing from {}", path.display()))
    }

    fn spawn_enforcement_probe(group: &RendererCgroup, mode: &str) -> std::process::Child {
        let name = group
            .path_for_test()
            .file_name()
            .unwrap()
            .to_string_lossy()
            .to_string();

        let executable = std::env::current_exe().unwrap();
        let mut command = renderer_command(
            &executable,
            &[
                "--exact",
                "linux::tests::renderer_cgroup_enforces_cpu_memory_and_task_limits",
                "--ignored",
                "--nocapture",
            ],
            Some(group),
        )
        .unwrap();
        command
            .env("KATZ_ENFORCEMENT_PROBE", mode)
            .env("KATZ_EXPECTED_RENDERER_CGROUP", name);
        command.spawn().expect("enforcement probe should spawn")
    }

    #[test]
    #[ignore = "requires delegated cgroup v2; verifies CPU throttling, memory OOM, and pids task limits"]
    fn renderer_cgroup_enforces_cpu_memory_and_task_limits() {
        use std::os::unix::process::ExitStatusExt;

        if let Ok(mode) = std::env::var("KATZ_ENFORCEMENT_PROBE") {
            let expected = std::env::var("KATZ_EXPECTED_RENDERER_CGROUP").unwrap();
            let membership = std::fs::read_to_string("/proc/self/cgroup").unwrap();
            assert!(
                membership.lines().any(|line| line.ends_with(&expected)),
                "probe child outside its renderer cgroup: {membership}"
            );

            match mode.as_str() {
                "cpu" => {
                    let deadline = std::time::Instant::now() + std::time::Duration::from_secs(2);
                    let mut iterations = 0u64;
                    while std::time::Instant::now() < deadline {
                        iterations = iterations.wrapping_add(1);
                        std::hint::black_box(iterations);
                    }
                    assert!(iterations > 0);
                }
                "memory" => {
                    const ALLOCATION: usize = 256 * 1024 * 1024;
                    let mut memory = Vec::new();
                    memory.try_reserve_exact(ALLOCATION).unwrap();
                    memory.resize(ALLOCATION, 0x5a);
                    std::hint::black_box(&memory);
                    std::thread::sleep(std::time::Duration::from_secs(5));
                }
                "pids" => {
                    use std::sync::Arc;
                    use std::sync::atomic::{AtomicBool, Ordering};

                    let release = Arc::new(AtomicBool::new(false));
                    let mut workers = Vec::new();
                    let mut limit_reached = false;

                    // Bounded attempts prevent an unbounded thread burst if
                    // the pids controller is not enforcing the configured cap.
                    for _ in 0..64 {
                        let worker_release = Arc::clone(&release);
                        match std::thread::Builder::new().spawn(move || {
                            while !worker_release.load(Ordering::Acquire) {
                                std::thread::sleep(std::time::Duration::from_millis(5));
                            }
                        }) {
                            Ok(worker) => workers.push(worker),
                            Err(error) => {
                                assert_eq!(
                                    error.raw_os_error(),
                                    Some(libc::EAGAIN),
                                    "task creation should fail at pids.max, not for an unrelated reason"
                                );
                                limit_reached = true;
                                break;
                            }
                        }
                    }

                    release.store(true, Ordering::Release);
                    for worker in workers {
                        worker.join().expect("task-limit probe worker should exit");
                    }

                    assert!(
                        limit_reached,
                        "pids.max did not prevent task creation within 64 attempts"
                    );
                }
                _ => panic!("unknown enforcement probe mode: {mode}"),
            }
            return;
        }

        let root = std::env::var_os("KATZ_TEST_RENDERER_CGROUP_ROOT")
            .expect("set KATZ_TEST_RENDERER_CGROUP_ROOT to a delegated cgroup v2 root");
        let mut group = RendererCgroup::prepare_under_root(Path::new(&root)).unwrap();
        let directory = group.path_for_test().to_path_buf();

        // Phase 1: a 1% single-CPU quota.
        std::fs::write(
            directory.join("cpu.max"),
            format!("1000 {CGROUP_CPU_PERIOD_US}\n"),
        )
        .unwrap();

        let cpu_stat = directory.join("cpu.stat");
        let throttled_before = read_enforcement_counter(&cpu_stat, "nr_throttled");
        let throttle_time_before = read_enforcement_counter(&cpu_stat, "throttled_usec");

        let mut cpu_child = spawn_enforcement_probe(&group, "cpu");
        let cpu_pid = cpu_child.id();
        let members = std::fs::read_to_string(directory.join("cgroup.procs")).unwrap();

        if !members
            .lines()
            .any(|line| line.trim() == cpu_pid.to_string())
        {
            let _ = cpu_child.kill();
            let _ = cpu_child.wait();
            let cleanup = group.cleanup();
            panic!("CPU probe not attached to cgroup: {members}; cleanup={cleanup:?}");
        }

        let cpu_status = cpu_child.wait().unwrap();
        let throttled_after = read_enforcement_counter(&cpu_stat, "nr_throttled");
        let throttle_time_after = read_enforcement_counter(&cpu_stat, "throttled_usec");

        // Phase 2: 64 MiB memory limit with swap disabled where available.
        const MEMORY_LIMIT: u64 = 64 * 1024 * 1024;
        std::fs::write(directory.join("memory.max"), format!("{MEMORY_LIMIT}\n")).unwrap();

        let swap_max = directory.join("memory.swap.max");
        if swap_max.exists() {
            std::fs::write(&swap_max, "0\n").unwrap();
        }

        let events = directory.join("memory.events");
        let oom_before = read_enforcement_counter(&events, "oom_kill");

        let mut memory_child = spawn_enforcement_probe(&group, "memory");
        let memory_status = memory_child.wait().unwrap();
        let oom_after = read_enforcement_counter(&events, "oom_kill");

        assert!(
            cpu_status.success(),
            "CPU probe exited unsuccessfully: {cpu_status}"
        );
        assert!(
            throttled_after > throttled_before,
            "nr_throttled did not increase: {throttled_before} -> {throttled_after}"
        );
        assert!(
            throttle_time_after > throttle_time_before,
            "throttled_usec did not increase: {throttle_time_before} -> {throttle_time_after}"
        );

        assert_eq!(
            memory_status.signal(),
            Some(libc::SIGKILL),
            "memory probe should be killed by the cgroup OOM killer: {memory_status}"
        );
        assert!(
            oom_after > oom_before,
            "memory.events oom_kill did not increase: {oom_before} -> {oom_after}"
        );

        // Phase 3: limit the renderer to 16 tasks and verify the kernel
        // rejects additional thread creation with EAGAIN.
        const TASK_LIMIT: u64 = 16;
        std::fs::write(directory.join("pids.max"), format!("{TASK_LIMIT}\n")).unwrap();

        let pids_events = directory.join("pids.events");
        let pids_max_before = read_enforcement_counter(&pids_events, "max");

        let mut pids_child = spawn_enforcement_probe(&group, "pids");
        let pids_status = pids_child.wait().unwrap();
        let pids_max_after = read_enforcement_counter(&pids_events, "max");

        group
            .cleanup()
            .expect("task enforcement cgroup should be removable");

        assert!(
            pids_status.success(),
            "task-limit probe exited unsuccessfully: {pids_status}"
        );
        assert!(
            pids_max_after > pids_max_before,
            "pids.events max did not increase: {pids_max_before} -> {pids_max_after}"
        );
    }

    #[test]
    fn renderer_credential_policy_rejects_root_and_capabilities() {
        let clean = [LinuxCapabilityData::default(); 2];

        assert!(
            renderer_credentials_are_unprivileged(1000, 1000, 1000, &clean),
            "ordinary unprivileged identity should be accepted"
        );

        for (real, effective, saved) in [(0, 1000, 1000), (1000, 0, 1000), (1000, 1000, 0)] {
            assert!(
                !renderer_credentials_are_unprivileged(real, effective, saved, &clean),
                "root real/effective/saved UID must be rejected"
            );
        }

        for capability in 0..3 {
            let mut active = clean;
            match capability {
                0 => active[0].effective = 1,
                1 => active[0].permitted = 1,
                _ => active[0].inheritable = 1,
            }

            assert!(
                !renderer_credentials_are_unprivileged(1000, 1000, 1000, &active),
                "nonzero capability sets must be rejected"
            );
        }
    }

    #[test]
    #[ignore = "requires unprivileged user namespaces, uidmap helpers, and subordinate-ID delegation"]
    fn renderer_command_closes_inherited_descriptors_before_entry() {
        const PROBE: &str = "KATZ_LINUX_PREEXEC_FD_PROBE";
        const FD_ENV: &str = "KATZ_LINUX_PREEXEC_FD_NUMBER";

        if std::env::var_os(PROBE).is_some() {
            ensure_renderer_namespace_credentials()
                .expect("renderer must enter the mapped, group-free, capability-free namespace");

            assert_eq!(
                unsafe { libc::prctl(PR_GET_NO_NEW_PRIVS, 0, 0, 0, 0) },
                1,
                "no_new_privs must be set before Katz starts"
            );

            let fd = std::env::var(FD_ENV)
                .unwrap()
                .parse::<libc::c_int>()
                .unwrap();

            assert_eq!(
                unsafe { libc::fcntl(fd, libc::F_GETFD) },
                -1,
                "inherited descriptor must be closed before Rust entry"
            );
            assert_eq!(
                std::io::Error::last_os_error().raw_os_error(),
                Some(libc::EBADF)
            );
            return;
        }

        // pipe() deliberately creates descriptors without FD_CLOEXEC.
        let mut descriptors = [0; 2];
        assert_eq!(
            unsafe { libc::pipe(descriptors.as_mut_ptr()) },
            0,
            "test pipe should be created"
        );

        let executable = std::env::current_exe().unwrap();
        let mut command = renderer_command(
            &executable,
            &[
                "--exact",
                "linux::tests::renderer_command_closes_inherited_descriptors_before_entry",
            ],
            None,
        )
        .expect("namespace renderer command should be configured");
        command
            .env(PROBE, "1")
            .env(FD_ENV, descriptors[0].to_string());

        let output = command.output();

        unsafe {
            libc::close(descriptors[0]);
            libc::close(descriptors[1]);
        }

        let output = output.expect("namespace renderer probe should start");
        assert!(
            output.status.success(),
            "renderer namespace/descriptor probe failed.\nstdout:\n{}\nstderr:\n{}",
            String::from_utf8_lossy(&output.stdout),
            String::from_utf8_lossy(&output.stderr)
        );
    }

    #[test]
    fn renderer_closes_inherited_file_descriptors_in_child_process() {
        const PROBE: &str = "KATZ_LINUX_FD_CLEANUP_PROBE";
        const FD_ENV: &str = "KATZ_LINUX_FD_CLEANUP_NUMBER";

        if std::env::var_os(PROBE).is_some() {
            let fd = std::env::var(FD_ENV)
                .unwrap()
                .parse::<libc::c_int>()
                .unwrap();

            assert!(
                unsafe { libc::fcntl(fd, libc::F_GETFD) } >= 0,
                "test pipe descriptor must be inherited before sandbox setup"
            );

            apply_renderer_sandbox_inner().expect("renderer sandbox should apply");

            assert_eq!(
                unsafe { libc::fcntl(fd, libc::F_GETFD) },
                -1,
                "inherited descriptor must be closed"
            );
            assert_eq!(
                std::io::Error::last_os_error().raw_os_error(),
                Some(libc::EBADF)
            );
            return;
        }

        // pipe() deliberately creates descriptors without FD_CLOEXEC.
        let mut descriptors = [0; 2];
        assert_eq!(
            unsafe { libc::pipe(descriptors.as_mut_ptr()) },
            0,
            "test pipe should be created"
        );

        let output = Command::new(std::env::current_exe().unwrap())
            .args([
                "--exact",
                "linux::tests::renderer_closes_inherited_file_descriptors_in_child_process",
            ])
            .env(PROBE, "1")
            .env(FD_ENV, descriptors[0].to_string())
            .output();

        unsafe {
            libc::close(descriptors[0]);
            libc::close(descriptors[1]);
        }

        let output = output.expect("descriptor probe child should start");
        assert!(
            output.status.success(),
            "descriptor cleanup test failed.\nstdout:\n{}\nstderr:\n{}",
            String::from_utf8_lossy(&output.stdout),
            String::from_utf8_lossy(&output.stderr)
        );
    }

    #[test]
    fn renderer_resource_limits_are_applied_in_child_process() {
        const PROBE: &str = "KATZ_LINUX_LIMIT_PROBE";

        if std::env::var_os(PROBE).is_some() {
            apply_renderer_sandbox_inner().expect("renderer limits should apply");

            let address = read_limit(libc::RLIMIT_AS);
            assert_eq!(address.rlim_cur, ADDRESS_SPACE_LIMIT as libc::rlim_t);
            assert_eq!(address.rlim_max, ADDRESS_SPACE_LIMIT as libc::rlim_t);

            let files = read_limit(libc::RLIMIT_NOFILE);
            assert_eq!(files.rlim_cur, OPEN_FILE_LIMIT as libc::rlim_t);
            assert_eq!(files.rlim_max, OPEN_FILE_LIMIT as libc::rlim_t);

            let core = read_limit(libc::RLIMIT_CORE);
            assert_eq!(core.rlim_cur, 0);
            assert_eq!(core.rlim_max, 0);
            return;
        }

        let parent_limit = read_limit(libc::RLIMIT_AS);
        let executable = std::env::current_exe().unwrap();

        let output = Command::new(executable)
            .args([
                "--exact",
                "linux::tests::renderer_resource_limits_are_applied_in_child_process",
                "--nocapture",
            ])
            .env(PROBE, "1")
            .output()
            .expect("child test process should start");

        assert!(
            output.status.success(),
            "child test failed: {}",
            String::from_utf8_lossy(&output.stderr)
        );

        assert_eq!(
            read_limit(libc::RLIMIT_AS).rlim_cur,
            parent_limit.rlim_cur,
            "parent process limits must remain unchanged"
        );
    }

    #[test]
    fn landlock_scopes_signals_to_its_domain_when_supported() {
        const PROBE: &str = "KATZ_LINUX_LANDLOCK_SIGNAL_PROBE";

        if std::env::var_os(PROBE).is_some() {
            let abi = unsafe {
                libc::syscall(
                    libc::SYS_landlock_create_ruleset,
                    std::ptr::null::<RulesetAttr>(),
                    0usize,
                    1u32,
                )
            };

            assert!(abi >= 1, "Landlock must be available");

            // Signal scoping was introduced in ABI 6.
            if abi < 6 {
                return;
            }

            let parent_pid = unsafe { libc::getppid() };

            assert_eq!(
                unsafe { libc::kill(parent_pid, 0) },
                0,
                "same-user parent should be signalable before Landlock"
            );

            apply_landlock().expect("Landlock scope restrictions should apply");

            assert_eq!(
                unsafe { libc::kill(parent_pid, 0) },
                -1,
                "parent outside the renderer Landlock domain must be protected"
            );
            assert_eq!(
                std::io::Error::last_os_error().raw_os_error(),
                Some(libc::EPERM),
                "Landlock signal scope must reject an external target"
            );
            return;
        }

        let output = Command::new(std::env::current_exe().unwrap())
            .args([
                "--exact",
                "linux::tests::landlock_scopes_signals_to_its_domain_when_supported",
            ])
            .env(PROBE, "1")
            .output()
            .expect("Landlock signal probe child should start");

        assert!(
            output.status.success(),
            "Landlock signal scope test failed.\nstdout:\n{}\nstderr:\n{}",
            String::from_utf8_lossy(&output.stdout),
            String::from_utf8_lossy(&output.stderr)
        );
    }

    #[test]
    fn landlock_restricts_filesystem_in_child_process() {
        const PROBE: &str = "KATZ_LINUX_LANDLOCK_PROBE";

        if std::env::var_os(PROBE).is_some() {
            apply_landlock().expect("Landlock should apply in the child");

            let private = std::env::var_os("KATZ_LANDLOCK_PRIVATE").unwrap();
            let outside = std::env::var_os("KATZ_LANDLOCK_OUTSIDE").unwrap();

            let read_error =
                std::fs::read(private).expect_err("home-directory file must not be readable");
            assert_eq!(read_error.kind(), std::io::ErrorKind::PermissionDenied);

            let write_error = std::fs::write(outside, b"blocked")
                .expect_err("temporary directory must not be writable");
            assert_eq!(write_error.kind(), std::io::ErrorKind::PermissionDenied);

            if let Some(group_file) = std::env::var_os("KATZ_LANDLOCK_GROUP_FILE") {
                let error = std::fs::File::open(group_file)
                    .expect_err("Landlock must block host-readable group files outside /usr");
                assert_eq!(
                    error.kind(),
                    std::io::ErrorKind::PermissionDenied,
                    "host-readable group file must remain blocked by Landlock"
                );
            }

            assert!(std::fs::read_dir("/usr").is_ok());
            return;
        }

        let home = std::env::var_os("HOME").expect("HOME must be configured");
        let private =
            std::path::PathBuf::from(home).join(format!(".katz-landlock-{}", std::process::id()));
        let outside = std::env::temp_dir().join(format!("katz-landlock-{}", std::process::id()));

        std::fs::write(&private, b"private host data").unwrap();

        let group_file = host_readable_group_fixture(std::path::Path::new("/var/log/dmesg.4.gz"));

        let mut command = Command::new(std::env::current_exe().unwrap());
        command
            .args([
                "--exact",
                "linux::tests::landlock_restricts_filesystem_in_child_process",
            ])
            .env(PROBE, "1")
            .env("KATZ_LANDLOCK_PRIVATE", &private)
            .env("KATZ_LANDLOCK_OUTSIDE", &outside);

        if let Some(group_file) = group_file {
            command.env("KATZ_LANDLOCK_GROUP_FILE", group_file);
        }

        let output = command.output().expect("child test should start");

        let _ = std::fs::remove_file(&private);
        let _ = std::fs::remove_file(&outside);

        assert!(
            output.status.success(),
            "Landlock test failed.\nstdout:\n{}\nstderr:\n{}",
            String::from_utf8_lossy(&output.stdout),
            String::from_utf8_lossy(&output.stderr)
        );
    }

    #[test]
    fn seccomp_denies_filesystem_metadata_mutations() {
        const PROBE: &str = "KATZ_LINUX_METADATA_MUTATION_PROBE";

        if std::env::var_os(PROBE).is_some() {
            apply_renderer_sandbox_inner().expect("renderer sandbox should apply");

            for &(name, number) in FILE_METADATA_MUTATION_SYSCALLS {
                // Invalid arguments would reach the syscall implementation
                // and produce a different errno. EPERM confirms seccomp
                // rejected the operation before filesystem access.
                let result = unsafe {
                    libc::syscall(number, 0usize, 0usize, 0usize, 0usize, 0usize, 0usize)
                };

                assert_eq!(result, -1, "{name} must be blocked by seccomp");
                assert_eq!(
                    std::io::Error::last_os_error().raw_os_error(),
                    Some(libc::EPERM),
                    "{name} must fail with EPERM"
                );
            }

            return;
        }

        let output = Command::new(std::env::current_exe().unwrap())
            .args([
                "--exact",
                "linux::tests::seccomp_denies_filesystem_metadata_mutations",
            ])
            .env(PROBE, "1")
            .output()
            .expect("metadata seccomp probe should start");

        assert!(
            output.status.success(),
            "metadata seccomp test failed.\nstdout:\n{}\nstderr:\n{}",
            String::from_utf8_lossy(&output.stdout),
            String::from_utf8_lossy(&output.stderr)
        );
    }

    #[test]
    fn seccomp_preserves_filesystem_metadata_reads() {
        const PROBE: &str = "KATZ_LINUX_METADATA_READ_PROBE";

        if std::env::var_os(PROBE).is_some() {
            apply_renderer_sandbox_inner().expect("renderer sandbox should apply");

            let path = std::ffi::CString::new("/usr").unwrap();

            let path_metadata =
                std::fs::metadata("/usr").expect("stat metadata for permitted /usr directory");
            assert!(path_metadata.is_dir());

            let directory = std::fs::File::open("/usr").expect("open permitted /usr directory");
            let descriptor_metadata = directory
                .metadata()
                .expect("fstat metadata for permitted /usr directory");
            assert!(descriptor_metadata.is_dir());

            let access_result = unsafe { libc::access(path.as_ptr(), libc::R_OK) };
            assert_eq!(
                access_result, 0,
                "access read check for permitted /usr directory should succeed"
            );

            return;
        }

        let output = Command::new(std::env::current_exe().unwrap())
            .args([
                "--exact",
                "linux::tests::seccomp_preserves_filesystem_metadata_reads",
            ])
            .env(PROBE, "1")
            .output()
            .expect("metadata read probe should start");

        assert!(
            output.status.success(),
            "metadata read probe failed.\\nstdout:\\n{}\\nstderr:\\n{}",
            String::from_utf8_lossy(&output.stdout),
            String::from_utf8_lossy(&output.stderr)
        );
    }

    #[test]
    fn seccomp_denies_modern_mount_and_kernel_keyring_apis() {
        const PROBE: &str = "KATZ_LINUX_MOUNT_KEYRING_PROBE";

        if std::env::var_os(PROBE).is_some() {
            apply_renderer_sandbox_inner().expect("renderer sandbox should apply");

            let denied_syscalls = [
                ("open_tree", libc::SYS_open_tree),
                ("move_mount", libc::SYS_move_mount),
                ("fsopen", libc::SYS_fsopen),
                ("fsconfig", libc::SYS_fsconfig),
                ("fsmount", libc::SYS_fsmount),
                ("fspick", libc::SYS_fspick),
                ("mount_setattr", libc::SYS_mount_setattr),
                ("open_tree_attr", SYS_OPEN_TREE_ATTR),
                ("add_key", libc::SYS_add_key),
                ("request_key", libc::SYS_request_key),
                ("keyctl", libc::SYS_keyctl),
            ];

            for (name, number) in denied_syscalls {
                // Invalid arguments would produce a different error if the
                // syscall reached the kernel implementation. EPERM proves
                // that seccomp rejected it first.
                let result = unsafe {
                    libc::syscall(number, 0usize, 0usize, 0usize, 0usize, 0usize, 0usize)
                };

                assert_eq!(result, -1, "{name} must be blocked by seccomp");
                assert_eq!(
                    std::io::Error::last_os_error().raw_os_error(),
                    Some(libc::EPERM),
                    "{name} must fail with EPERM"
                );
            }

            return;
        }

        let output = Command::new(std::env::current_exe().unwrap())
            .args([
                "--exact",
                "linux::tests::seccomp_denies_modern_mount_and_kernel_keyring_apis",
            ])
            .env(PROBE, "1")
            .output()
            .expect("mount/keyring seccomp probe should start");

        assert!(
            output.status.success(),
            "mount/keyring seccomp probe failed.\nstdout:\n{}\nstderr:\n{}",
            String::from_utf8_lossy(&output.stdout),
            String::from_utf8_lossy(&output.stderr)
        );
    }

    #[test]
    fn seccomp_filter_synchronizes_to_existing_threads() {
        const PROBE: &str = "KATZ_LINUX_SECCOMP_TSYNC_PROBE";

        if std::env::var_os(PROBE).is_some() {
            let (started_tx, started_rx) = std::sync::mpsc::sync_channel(0);
            let (release_tx, release_rx) = std::sync::mpsc::sync_channel(0);

            let worker = std::thread::spawn(move || {
                started_tx.send(()).expect("worker startup signal");
                release_rx.recv().expect("worker release signal");

                let socket = unsafe {
                    libc::socket(libc::AF_INET, libc::SOCK_STREAM | libc::SOCK_CLOEXEC, 0)
                };

                let errno = if socket < 0 {
                    std::io::Error::last_os_error().raw_os_error()
                } else {
                    unsafe { libc::close(socket) };
                    None
                };

                (socket, errno)
            });

            // Ensure the worker exists before installing the filter.
            started_rx.recv().expect("worker should start");

            install_seccomp_filter().expect("seccomp TSYNC should synchronize every thread");

            release_tx.send(()).expect("release worker");

            let (socket, errno) = worker.join().expect("worker should finish");
            assert_eq!(socket, -1, "worker thread must inherit seccomp");
            assert_eq!(
                errno,
                Some(libc::EPERM),
                "worker socket creation must be denied"
            );

            return;
        }

        let output = Command::new(std::env::current_exe().unwrap())
            .args([
                "--exact",
                "linux::tests::seccomp_filter_synchronizes_to_existing_threads",
            ])
            .env(PROBE, "1")
            .output()
            .expect("seccomp TSYNC probe process should start");

        assert!(
            output.status.success(),
            "seccomp TSYNC test failed.\nstdout:\n{}\nstderr:\n{}",
            String::from_utf8_lossy(&output.stdout),
            String::from_utf8_lossy(&output.stderr)
        );
    }

    #[test]
    fn seccomp_denies_network_socket_creation_in_child_process() {
        const PROBE: &str = "KATZ_LINUX_SECCOMP_PROBE";

        if std::env::var_os(PROBE).is_some() {
            apply_renderer_sandbox_inner().expect("renderer sandbox should apply");

            let fd =
                unsafe { libc::socket(libc::AF_INET, libc::SOCK_STREAM | libc::SOCK_CLOEXEC, 0) };

            assert_eq!(fd, -1, "network socket creation must be denied");
            assert_eq!(
                std::io::Error::last_os_error().raw_os_error(),
                Some(libc::EPERM)
            );
            return;
        }

        let output = Command::new(std::env::current_exe().unwrap())
            .args([
                "--exact",
                "linux::tests::seccomp_denies_network_socket_creation_in_child_process",
            ])
            .env(PROBE, "1")
            .output()
            .expect("seccomp probe child should start");

        assert!(
            output.status.success(),
            "seccomp probe failed.\nstdout:\n{}\nstderr:\n{}",
            String::from_utf8_lossy(&output.stdout),
            String::from_utf8_lossy(&output.stderr)
        );
    }

    #[test]
    fn seccomp_blocks_process_escape_but_preserves_threads() {
        const PROBE: &str = "KATZ_LINUX_PROCESS_SECCOMP_PROBE";

        if std::env::var_os(PROBE).is_some() {
            let parent_pid = unsafe { libc::getppid() };

            // The parent is the test harness and shares this child's UID.
            // Signal zero checks permission without delivering a signal.
            assert_eq!(
                unsafe { libc::kill(parent_pid, 0) },
                0,
                "test parent should be signalable before seccomp"
            );

            apply_renderer_sandbox_inner().expect("renderer sandbox should apply");

            let signal_probes = [
                (libc::SYS_kill, parent_pid as libc::c_long, 0, 0, 0, 0, 0),
                (libc::SYS_tkill, parent_pid as libc::c_long, 0, 0, 0, 0, 0),
                (
                    libc::SYS_tgkill,
                    parent_pid as libc::c_long,
                    parent_pid as libc::c_long,
                    0,
                    0,
                    0,
                    0,
                ),
                (
                    libc::SYS_rt_sigqueueinfo,
                    parent_pid as libc::c_long,
                    0,
                    0,
                    0,
                    0,
                    0,
                ),
                (
                    libc::SYS_rt_tgsigqueueinfo,
                    parent_pid as libc::c_long,
                    parent_pid as libc::c_long,
                    0,
                    0,
                    0,
                    0,
                ),
            ];

            for (number, a, b, c, d, e, f) in signal_probes {
                let result = unsafe { libc::syscall(number, a, b, c, d, e, f) };
                assert_eq!(result, -1, "signal syscall {number} must be denied");
                assert_eq!(
                    std::io::Error::last_os_error().raw_os_error(),
                    Some(libc::EPERM),
                    "signal syscall {number} should fail with EPERM"
                );
            }

            let fork_result = unsafe { libc::fork() };
            assert_eq!(fork_result, -1, "fork must be denied");
            assert_eq!(
                std::io::Error::last_os_error().raw_os_error(),
                Some(libc::EPERM)
            );

            let clone3_result = unsafe {
                libc::syscall(libc::SYS_clone3, std::ptr::null::<libc::c_void>(), 0usize)
            };
            assert_eq!(clone3_result, -1, "clone3 must be disabled");
            assert_eq!(
                std::io::Error::last_os_error().raw_os_error(),
                Some(libc::ENOSYS)
            );

            let (required_flags, _) = renderer_thread_clone_flag_masks();

            let mut invalid_clone_flags: Vec<(&str, libc::c_long)> = vec![
                (
                    "missing required pthread flags",
                    libc::CLONE_THREAD as libc::c_long,
                ),
                (
                    "nonzero exit signal",
                    (required_flags | libc::SIGCHLD as u32) as libc::c_long,
                ),
                (
                    "new user namespace",
                    (required_flags | libc::CLONE_NEWUSER as u32) as libc::c_long,
                ),
                (
                    "unapproved extra flag",
                    (required_flags | (1u32 << 31)) as libc::c_long,
                ),
            ];

            #[cfg(target_pointer_width = "64")]
            invalid_clone_flags.push((
                "nonzero upper 32-bit flags word",
                (1u64 << 32) as libc::c_long,
            ));

            for (description, flags) in invalid_clone_flags {
                let result = unsafe {
                    libc::syscall(libc::SYS_clone, flags, 0usize, 0usize, 0usize, 0usize)
                };

                // Clean up defensively if a policy regression unexpectedly
                // permits process creation.
                if result == 0 {
                    unsafe { libc::_exit(121) };
                }
                if result > 0 {
                    let mut status = 0;
                    unsafe {
                        libc::waitpid(result as libc::pid_t, &mut status, 0);
                    }
                }

                assert_eq!(result, -1, "clone with {description} must be denied");
                assert_eq!(
                    std::io::Error::last_os_error().raw_os_error(),
                    Some(libc::EPERM),
                    "clone with {description} must fail with EPERM"
                );
            }

            let clone_result = unsafe {
                libc::syscall(
                    libc::SYS_clone,
                    libc::SIGCHLD as libc::c_long,
                    0usize,
                    0usize,
                    0usize,
                    0usize,
                )
            };
            if clone_result == 0 {
                unsafe { libc::_exit(0) };
            }
            if clone_result > 0 {
                let mut status = 0;
                unsafe {
                    libc::waitpid(clone_result as libc::pid_t, &mut status, 0);
                }
            }
            assert_eq!(clone_result, -1, "process-style clone must be denied");
            assert_eq!(
                std::io::Error::last_os_error().raw_os_error(),
                Some(libc::EPERM)
            );

            let exec_result =
                unsafe { libc::execve(std::ptr::null(), std::ptr::null(), std::ptr::null()) };
            assert_eq!(exec_result, -1, "execve must be denied");
            assert_eq!(
                std::io::Error::last_os_error().raw_os_error(),
                Some(libc::EPERM)
            );

            let io_uring_result = unsafe {
                libc::syscall(
                    libc::SYS_io_uring_setup,
                    1u32,
                    std::ptr::null_mut::<libc::c_void>(),
                )
            };
            assert_eq!(io_uring_result, -1, "io_uring_setup must be denied");
            assert_eq!(
                std::io::Error::last_os_error().raw_os_error(),
                Some(libc::EPERM)
            );

            let thread_value = std::thread::spawn(|| 42)
                .join()
                .expect("ordinary renderer thread should still work");
            assert_eq!(thread_value, 42);
            return;
        }

        let output = Command::new(std::env::current_exe().unwrap())
            .args([
                "--exact",
                "linux::tests::seccomp_blocks_process_escape_but_preserves_threads",
            ])
            .env(PROBE, "1")
            .output()
            .expect("seccomp process probe should start");

        assert!(
            output.status.success(),
            "process seccomp probe failed.\nstdout:\n{}\nstderr:\n{}",
            String::from_utf8_lossy(&output.stdout),
            String::from_utf8_lossy(&output.stderr)
        );
    }
}
