use std::{
    ffi::c_void,
    ptr::{self, NonNull},
};

use windows_sys::Win32::Security::Isolation::{
    CreateAppContainerProfile, DeriveAppContainerSidFromAppContainerName,
};
use windows_sys::Win32::Security::{FreeSid, PSID};

const PROFILE_NAME: &str = "KatCodes420.KatzBrowser.Renderer";
const DISPLAY_NAME: &str = "Katz Browser Renderer";
const DESCRIPTION: &str = "Low-privilege renderer for Katz Browser.";
const HRESULT_ALREADY_EXISTS: i32 = 0x8007_00B7u32 as i32;
const PROCESS_CREATION_CHILD_PROCESS_RESTRICTED: u32 = 0x01;

/// Owns the allocated SID for the persistent renderer AppContainer profile.
#[derive(Debug)]
pub struct AppContainerProfile {
    sid: NonNull<c_void>,
}

impl Drop for AppContainerProfile {
    fn drop(&mut self) {
        // SAFETY: The SID is owned exclusively by this object and was
        // allocated by CreateAppContainerProfile or the Derive API.
        unsafe {
            FreeSid(self.sid.as_ptr());
        }
    }
}

/// Create or retrieve Katz's per-user renderer AppContainer profile.
///
/// Dropping the returned value frees its SID allocation, but deliberately
/// does not delete the persistent Windows AppContainer profile.
pub fn create_or_open_renderer_profile() -> Result<AppContainerProfile, crate::SandboxError> {
    let name = wide(PROFILE_NAME);
    let display = wide(DISPLAY_NAME);
    let description = wide(DESCRIPTION);

    let mut sid: PSID = ptr::null_mut();

    // SAFETY: All strings are valid, null-terminated UTF-16 strings.
    // No optional capabilities are granted.
    let result = unsafe {
        CreateAppContainerProfile(
            name.as_ptr(),
            display.as_ptr(),
            description.as_ptr(),
            ptr::null(),
            0,
            &mut sid,
        )
    };

    if result == HRESULT_ALREADY_EXISTS {
        // SAFETY: The profile name is valid and sid is a writable output slot.
        let derive_result =
            unsafe { DeriveAppContainerSidFromAppContainerName(name.as_ptr(), &mut sid) };

        if derive_result != 0 {
            free_sid_if_present(sid);
            return Err(crate::SandboxError::WindowsApiFailure {
                operation: "DeriveAppContainerSidFromAppContainerName",
                hresult: derive_result,
            });
        }
    } else if result != 0 {
        free_sid_if_present(sid);
        return Err(crate::SandboxError::WindowsApiFailure {
            operation: "CreateAppContainerProfile",
            hresult: result,
        });
    }

    let sid = NonNull::new(sid).ok_or(crate::SandboxError::UnexpectedNullSid {
        operation: "AppContainer profile creation",
    })?;

    Ok(AppContainerProfile { sid })
}

fn free_sid_if_present(sid: PSID) {
    if !sid.is_null() {
        // SAFETY: This SID came from one of the AppContainer SID APIs.
        unsafe {
            FreeSid(sid);
        }
    }
}

fn wide(value: &str) -> Vec<u16> {
    value.encode_utf16().chain(std::iter::once(0)).collect()
}

struct AppContainerAttributeList<'a> {
    _storage: Vec<usize>,
    list: windows_sys::Win32::System::Threading::LPPROC_THREAD_ATTRIBUTE_LIST,
    _capabilities: &'a windows_sys::Win32::Security::SECURITY_CAPABILITIES,
    _inherited_handles: &'a [windows_sys::Win32::Foundation::HANDLE],
    _child_process_policy: Box<u32>,
}

impl<'a> AppContainerAttributeList<'a> {
    fn new(
        capabilities: &'a windows_sys::Win32::Security::SECURITY_CAPABILITIES,
        inherited_handles: &'a [windows_sys::Win32::Foundation::HANDLE],
    ) -> Result<Self, crate::SandboxError> {
        use std::mem::{size_of, size_of_val};

        use windows_sys::Win32::{
            Foundation::GetLastError,
            Security::SECURITY_CAPABILITIES,
            System::Threading::{
                InitializeProcThreadAttributeList, PROC_THREAD_ATTRIBUTE_CHILD_PROCESS_POLICY,
                PROC_THREAD_ATTRIBUTE_HANDLE_LIST, PROC_THREAD_ATTRIBUTE_SECURITY_CAPABILITIES,
                UpdateProcThreadAttribute,
            },
        };

        // AppContainer, child-process restriction, and optional explicit handle list.
        let attribute_count = 2 + u32::from(!inherited_handles.is_empty());
        let mut required_size = 0usize;

        let sizing_call = unsafe {
            InitializeProcThreadAttributeList(
                ptr::null_mut(),
                attribute_count,
                0,
                &mut required_size,
            )
        };

        if sizing_call != 0 || required_size == 0 {
            let error = unsafe { GetLastError() };
            let hresult = if error == 0 {
                0
            } else {
                (0x8007_0000u32 | (error & 0xffff)) as i32
            };

            return Err(crate::SandboxError::WindowsApiFailure {
                operation: "InitializeProcThreadAttributeList size query",
                hresult,
            });
        }

        let word_count = required_size.div_ceil(size_of::<usize>());
        let mut storage = vec![0usize; word_count];
        let list = storage.as_mut_ptr().cast::<c_void>();

        let initialized = unsafe {
            InitializeProcThreadAttributeList(list, attribute_count, 0, &mut required_size)
        };

        if initialized == 0 {
            let error = unsafe { GetLastError() };
            let hresult = (0x8007_0000u32 | (error & 0xffff)) as i32;

            return Err(crate::SandboxError::WindowsApiFailure {
                operation: "InitializeProcThreadAttributeList",
                hresult,
            });
        }

        let updated = unsafe {
            UpdateProcThreadAttribute(
                list,
                0,
                PROC_THREAD_ATTRIBUTE_SECURITY_CAPABILITIES as usize,
                (capabilities as *const SECURITY_CAPABILITIES).cast(),
                size_of::<SECURITY_CAPABILITIES>(),
                ptr::null_mut(),
                ptr::null(),
            )
        };

        if updated == 0 {
            let error = unsafe { GetLastError() };
            let hresult = (0x8007_0000u32 | (error & 0xffff)) as i32;

            unsafe {
                windows_sys::Win32::System::Threading::DeleteProcThreadAttributeList(list);
            }

            return Err(crate::SandboxError::WindowsApiFailure {
                operation: "UpdateProcThreadAttribute",
                hresult,
            });
        }

        // Prevent the renderer from creating descendants. Keep the DWORD in
        // owned storage for the lifetime of the process-creation attribute list.
        let child_process_policy = Box::new(PROCESS_CREATION_CHILD_PROCESS_RESTRICTED);
        let policy_updated = unsafe {
            UpdateProcThreadAttribute(
                list,
                0,
                PROC_THREAD_ATTRIBUTE_CHILD_PROCESS_POLICY as usize,
                (&*child_process_policy as *const u32).cast(),
                size_of::<u32>(),
                ptr::null_mut(),
                ptr::null(),
            )
        };

        if policy_updated == 0 {
            let error = unsafe { GetLastError() };
            let hresult = (0x8007_0000u32 | (error & 0xffff)) as i32;

            unsafe {
                windows_sys::Win32::System::Threading::DeleteProcThreadAttributeList(list);
            }

            return Err(crate::SandboxError::WindowsApiFailure {
                operation: "UpdateProcThreadAttribute child-process policy",
                hresult,
            });
        }

        if !inherited_handles.is_empty() {
            let handles_updated = unsafe {
                UpdateProcThreadAttribute(
                    list,
                    0,
                    PROC_THREAD_ATTRIBUTE_HANDLE_LIST as usize,
                    inherited_handles.as_ptr().cast(),
                    size_of_val(inherited_handles),
                    ptr::null_mut(),
                    ptr::null(),
                )
            };

            if handles_updated == 0 {
                let error = unsafe { GetLastError() };
                let hresult = (0x8007_0000u32 | (error & 0xffff)) as i32;

                unsafe {
                    windows_sys::Win32::System::Threading::DeleteProcThreadAttributeList(list);
                }

                return Err(crate::SandboxError::WindowsApiFailure {
                    operation: "UpdateProcThreadAttribute handle list",
                    hresult,
                });
            }
        }

        Ok(Self {
            _storage: storage,
            list,
            _capabilities: capabilities,
            _inherited_handles: inherited_handles,
            _child_process_policy: child_process_policy,
        })
    }
}

impl Drop for AppContainerAttributeList<'_> {
    fn drop(&mut self) {
        unsafe {
            windows_sys::Win32::System::Threading::DeleteProcThreadAttributeList(self.list);
        }
    }
}

#[cfg(test)]
mod attribute_list_tests {
    use super::*;

    #[test]
    fn appcontainer_security_attribute_can_be_prepared() {
        let profile =
            create_or_open_renderer_profile().expect("renderer AppContainer profile should open");

        let capabilities = windows_sys::Win32::Security::SECURITY_CAPABILITIES {
            AppContainerSid: profile.sid.as_ptr(),
            Capabilities: ptr::null_mut(),
            CapabilityCount: 0,
            Reserved: 0,
        };

        use std::mem::size_of;

        use windows_sys::Win32::{
            Foundation::CloseHandle, Security::SECURITY_ATTRIBUTES, System::Pipes::CreatePipe,
        };

        let security_attributes = SECURITY_ATTRIBUTES {
            nLength: size_of::<SECURITY_ATTRIBUTES>() as u32,
            lpSecurityDescriptor: ptr::null_mut(),
            bInheritHandle: 1,
        };

        let mut pipe_read = ptr::null_mut();
        let mut pipe_write = ptr::null_mut();

        let created =
            unsafe { CreatePipe(&mut pipe_read, &mut pipe_write, &security_attributes, 0) };
        assert_ne!(created, 0, "test pipe creation should succeed");

        let inherited_handles = [pipe_read, pipe_write];

        let attributes = AppContainerAttributeList::new(&capabilities, &inherited_handles)
            .expect("AppContainer and handle-list attributes should initialize");

        drop(attributes);

        unsafe {
            CloseHandle(pipe_read);
            CloseHandle(pipe_write);
        }
    }
}

struct RendererPipes {
    parent_stdin: std::os::windows::io::OwnedHandle,
    child_stdin: std::os::windows::io::OwnedHandle,
    parent_stdout: std::os::windows::io::OwnedHandle,
    child_stdout: std::os::windows::io::OwnedHandle,
}

impl RendererPipes {
    fn new() -> Result<Self, crate::SandboxError> {
        let (child_stdin, parent_stdin) = create_inheritable_pipe()?;
        let (parent_stdout, child_stdout) = create_inheritable_pipe()?;

        set_handle_non_inheritable(&parent_stdin)?;
        set_handle_non_inheritable(&parent_stdout)?;

        Ok(Self {
            parent_stdin,
            child_stdin,
            parent_stdout,
            child_stdout,
        })
    }

    fn child_handles(&self) -> [windows_sys::Win32::Foundation::HANDLE; 2] {
        use std::os::windows::io::AsRawHandle;

        [
            self.child_stdin.as_raw_handle(),
            self.child_stdout.as_raw_handle(),
        ]
    }
}

fn create_inheritable_pipe() -> Result<
    (
        std::os::windows::io::OwnedHandle,
        std::os::windows::io::OwnedHandle,
    ),
    crate::SandboxError,
> {
    use std::mem::size_of;
    use std::os::windows::io::FromRawHandle;

    use windows_sys::Win32::{
        Foundation::{CloseHandle, GetLastError, HANDLE},
        Security::SECURITY_ATTRIBUTES,
        System::Pipes::CreatePipe,
    };

    let security = SECURITY_ATTRIBUTES {
        nLength: size_of::<SECURITY_ATTRIBUTES>() as u32,
        lpSecurityDescriptor: ptr::null_mut(),
        bInheritHandle: 1,
    };

    let mut read_handle: HANDLE = ptr::null_mut();
    let mut write_handle: HANDLE = ptr::null_mut();

    let created = unsafe { CreatePipe(&mut read_handle, &mut write_handle, &security, 0) };

    if created == 0 {
        let error = unsafe { GetLastError() };
        return Err(crate::SandboxError::WindowsApiFailure {
            operation: "CreatePipe",
            hresult: (0x8007_0000u32 | (error & 0xffff)) as i32,
        });
    }

    if read_handle.is_null() || write_handle.is_null() {
        unsafe {
            if !read_handle.is_null() {
                CloseHandle(read_handle);
            }
            if !write_handle.is_null() {
                CloseHandle(write_handle);
            }
        }

        return Err(crate::SandboxError::WindowsApiFailure {
            operation: "CreatePipe returned a null handle",
            hresult: 0,
        });
    }

    let read = unsafe { std::os::windows::io::OwnedHandle::from_raw_handle(read_handle) };
    let write = unsafe { std::os::windows::io::OwnedHandle::from_raw_handle(write_handle) };

    Ok((read, write))
}

fn set_handle_non_inheritable(
    handle: &std::os::windows::io::OwnedHandle,
) -> Result<(), crate::SandboxError> {
    use std::os::windows::io::AsRawHandle;

    use windows_sys::Win32::Foundation::{GetLastError, HANDLE_FLAG_INHERIT, SetHandleInformation};

    let updated = unsafe { SetHandleInformation(handle.as_raw_handle(), HANDLE_FLAG_INHERIT, 0) };

    if updated == 0 {
        let error = unsafe { GetLastError() };
        return Err(crate::SandboxError::WindowsApiFailure {
            operation: "SetHandleInformation",
            hresult: (0x8007_0000u32 | (error & 0xffff)) as i32,
        });
    }

    Ok(())
}

#[cfg(test)]
mod renderer_pipe_tests {
    use super::*;

    #[test]
    fn only_renderer_pipe_ends_are_inheritable() {
        use std::os::windows::io::AsRawHandle;

        use windows_sys::Win32::Foundation::{GetHandleInformation, HANDLE_FLAG_INHERIT};

        let pipes = RendererPipes::new().expect("renderer IPC pipes should be created");

        let parent_handles = [
            pipes.parent_stdin.as_raw_handle(),
            pipes.parent_stdout.as_raw_handle(),
        ];

        let child_handles = pipes.child_handles();

        for handle in parent_handles {
            let mut flags = 0u32;
            let queried = unsafe { GetHandleInformation(handle, &mut flags) };

            assert_ne!(queried, 0);
            assert_eq!(flags & HANDLE_FLAG_INHERIT, 0);
        }

        for handle in child_handles {
            let mut flags = 0u32;
            let queried = unsafe { GetHandleInformation(handle, &mut flags) };

            assert_ne!(queried, 0);
            assert_ne!(flags & HANDLE_FLAG_INHERIT, 0);
        }
    }
}

// Initial resource ceilings for the isolated renderer.
// Memory limits apply to committed virtual memory, not working-set RAM.
const RENDERER_MEMORY_LIMIT_BYTES: usize = 2 * 1024 * 1024 * 1024;
const RENDERER_ACTIVE_PROCESS_LIMIT: u32 = 1;
const RENDERER_CPU_RATE_LIMIT: u32 = 8_000; // 80% of total CPU capacity.

struct RendererJobObject {
    handle: windows_sys::Win32::Foundation::HANDLE,
}

impl RendererJobObject {
    fn new_kill_on_close() -> Result<Self, crate::SandboxError> {
        use std::mem::{size_of, zeroed};

        use windows_sys::Win32::{
            Foundation::{CloseHandle, GetLastError},
            System::JobObjects::{
                CreateJobObjectW, JOB_OBJECT_CPU_RATE_CONTROL_ENABLE,
                JOB_OBJECT_CPU_RATE_CONTROL_HARD_CAP, JOB_OBJECT_LIMIT_ACTIVE_PROCESS,
                JOB_OBJECT_LIMIT_JOB_MEMORY, JOB_OBJECT_LIMIT_KILL_ON_JOB_CLOSE,
                JOB_OBJECT_LIMIT_PROCESS_MEMORY, JOBOBJECT_CPU_RATE_CONTROL_INFORMATION,
                JOBOBJECT_CPU_RATE_CONTROL_INFORMATION_0, JOBOBJECT_EXTENDED_LIMIT_INFORMATION,
                JobObjectCpuRateControlInformation, JobObjectExtendedLimitInformation,
                SetInformationJobObject,
            },
        };

        let handle = unsafe { CreateJobObjectW(ptr::null(), ptr::null()) };

        if handle.is_null() {
            let error = unsafe { GetLastError() };
            return Err(crate::SandboxError::WindowsApiFailure {
                operation: "CreateJobObjectW",
                hresult: (0x8007_0000u32 | (error & 0xffff)) as i32,
            });
        }

        // SAFETY: These Windows API structures are plain C data structures.
        // Zero initializes all optional fields before setting the active limits.
        let mut limits: JOBOBJECT_EXTENDED_LIMIT_INFORMATION = unsafe { zeroed() };

        limits.BasicLimitInformation.LimitFlags = JOB_OBJECT_LIMIT_KILL_ON_JOB_CLOSE
            | JOB_OBJECT_LIMIT_PROCESS_MEMORY
            | JOB_OBJECT_LIMIT_JOB_MEMORY
            | JOB_OBJECT_LIMIT_ACTIVE_PROCESS;
        limits.BasicLimitInformation.ActiveProcessLimit = RENDERER_ACTIVE_PROCESS_LIMIT;
        limits.ProcessMemoryLimit = RENDERER_MEMORY_LIMIT_BYTES;
        limits.JobMemoryLimit = RENDERER_MEMORY_LIMIT_BYTES;

        let configured = unsafe {
            SetInformationJobObject(
                handle,
                JobObjectExtendedLimitInformation,
                (&mut limits as *mut JOBOBJECT_EXTENDED_LIMIT_INFORMATION).cast(),
                size_of::<JOBOBJECT_EXTENDED_LIMIT_INFORMATION>() as u32,
            )
        };

        if configured == 0 {
            let error = unsafe { GetLastError() };
            unsafe {
                CloseHandle(handle);
            }

            return Err(crate::SandboxError::WindowsApiFailure {
                operation: "SetInformationJobObject memory limits",
                hresult: (0x8007_0000u32 | (error & 0xffff)) as i32,
            });
        }

        let mut cpu_limits = JOBOBJECT_CPU_RATE_CONTROL_INFORMATION {
            ControlFlags: JOB_OBJECT_CPU_RATE_CONTROL_ENABLE | JOB_OBJECT_CPU_RATE_CONTROL_HARD_CAP,
            Anonymous: JOBOBJECT_CPU_RATE_CONTROL_INFORMATION_0 {
                CpuRate: RENDERER_CPU_RATE_LIMIT,
            },
        };

        let cpu_configured = unsafe {
            SetInformationJobObject(
                handle,
                JobObjectCpuRateControlInformation,
                (&mut cpu_limits as *mut JOBOBJECT_CPU_RATE_CONTROL_INFORMATION).cast(),
                size_of::<JOBOBJECT_CPU_RATE_CONTROL_INFORMATION>() as u32,
            )
        };

        if cpu_configured == 0 {
            let error = unsafe { GetLastError() };
            unsafe {
                CloseHandle(handle);
            }

            return Err(crate::SandboxError::WindowsApiFailure {
                operation: "SetInformationJobObject CPU rate control",
                hresult: (0x8007_0000u32 | (error & 0xffff)) as i32,
            });
        }

        Ok(Self { handle })
    }
}

impl Drop for RendererJobObject {
    fn drop(&mut self) {
        unsafe {
            windows_sys::Win32::Foundation::CloseHandle(self.handle);
        }
    }
}

#[cfg(test)]
mod job_object_tests {
    use super::*;

    #[test]
    fn renderer_job_enables_kill_on_close_and_memory_limits() {
        use std::mem::{size_of, zeroed};

        use windows_sys::Win32::System::JobObjects::{
            JOB_OBJECT_LIMIT_ACTIVE_PROCESS, JOB_OBJECT_LIMIT_JOB_MEMORY,
            JOB_OBJECT_LIMIT_KILL_ON_JOB_CLOSE, JOB_OBJECT_LIMIT_PROCESS_MEMORY,
            JOBOBJECT_EXTENDED_LIMIT_INFORMATION, JobObjectExtendedLimitInformation,
            QueryInformationJobObject,
        };

        let job = RendererJobObject::new_kill_on_close()
            .expect("renderer job should be created and configured");

        // SAFETY: This output structure is a plain C data structure.
        let mut limits: JOBOBJECT_EXTENDED_LIMIT_INFORMATION = unsafe { zeroed() };
        let mut returned_length = 0u32;

        let queried = unsafe {
            QueryInformationJobObject(
                job.handle,
                JobObjectExtendedLimitInformation,
                (&mut limits as *mut JOBOBJECT_EXTENDED_LIMIT_INFORMATION).cast(),
                size_of::<JOBOBJECT_EXTENDED_LIMIT_INFORMATION>() as u32,
                &mut returned_length,
            )
        };

        assert_ne!(queried, 0, "job limits should be queryable");

        let flags = limits.BasicLimitInformation.LimitFlags;
        assert_ne!(
            flags & JOB_OBJECT_LIMIT_KILL_ON_JOB_CLOSE,
            0,
            "kill-on-close should be enabled"
        );
        assert_ne!(
            flags & JOB_OBJECT_LIMIT_PROCESS_MEMORY,
            0,
            "per-process memory limit should be enabled"
        );
        assert_ne!(
            flags & JOB_OBJECT_LIMIT_JOB_MEMORY,
            0,
            "job-wide memory limit should be enabled"
        );

        assert_eq!(
            limits.ProcessMemoryLimit, RENDERER_MEMORY_LIMIT_BYTES,
            "per-process memory ceiling should match the configured value"
        );
        assert_eq!(
            limits.JobMemoryLimit, RENDERER_MEMORY_LIMIT_BYTES,
            "job-wide memory ceiling should match the configured value"
        );

        assert_ne!(
            flags & JOB_OBJECT_LIMIT_ACTIVE_PROCESS,
            0,
            "active-process limit should be enabled"
        );
        assert_eq!(
            limits.BasicLimitInformation.ActiveProcessLimit, RENDERER_ACTIVE_PROCESS_LIMIT,
            "job should permit only the renderer process"
        );
    }

    struct SuspendedTestProcess {
        process: std::os::windows::io::OwnedHandle,
        thread: std::os::windows::io::OwnedHandle,
    }

    impl Drop for SuspendedTestProcess {
        fn drop(&mut self) {
            use std::os::windows::io::AsRawHandle;

            use windows_sys::Win32::System::Threading::{TerminateProcess, WaitForSingleObject};

            // Also clean up if an assertion fails before the Job Object closes.
            unsafe {
                let process = self.process.as_raw_handle();
                let _ = TerminateProcess(process, 0);
                let _ = WaitForSingleObject(process, 5_000);
            }
        }
    }

    fn spawn_suspended_test_process_with_args(arguments: Option<&str>) -> SuspendedTestProcess {
        use std::{
            mem::{size_of, zeroed},
            os::windows::{
                ffi::OsStrExt,
                io::{FromRawHandle, OwnedHandle},
            },
            ptr,
        };

        use windows_sys::Win32::System::Threading::{
            CREATE_SUSPENDED, CreateProcessW, PROCESS_INFORMATION, STARTUPINFOW,
        };

        let executable = std::env::current_exe().expect("test executable path should be available");
        let application_name: Vec<u16> = executable
            .as_os_str()
            .encode_wide()
            .chain(std::iter::once(0))
            .collect();

        let mut command_line: Option<Vec<u16>> = arguments.map(|args| {
            let mut line = vec![b'"' as u16];
            line.extend(executable.as_os_str().encode_wide());
            line.extend([b'"' as u16, b' ' as u16]);
            line.extend(args.encode_utf16());
            line.push(0);
            line
        });
        let command_line_ptr = command_line
            .as_mut()
            .map_or(ptr::null_mut(), |line| line.as_mut_ptr());

        // SAFETY: These Windows structures are plain C data structures.
        let mut startup: STARTUPINFOW = unsafe { zeroed() };
        startup.cb = size_of::<STARTUPINFOW>() as u32;
        let mut process_info: PROCESS_INFORMATION = unsafe { zeroed() };

        // Keep the child suspended until it has been assigned to the Job Object.
        let created = unsafe {
            CreateProcessW(
                application_name.as_ptr(),
                command_line_ptr,
                ptr::null(),
                ptr::null(),
                0,
                CREATE_SUSPENDED,
                ptr::null(),
                ptr::null(),
                &startup,
                &mut process_info,
            )
        };

        assert_ne!(
            created,
            0,
            "a suspended test process should be created: {}",
            std::io::Error::last_os_error()
        );

        SuspendedTestProcess {
            process: unsafe { OwnedHandle::from_raw_handle(process_info.hProcess) },
            thread: unsafe { OwnedHandle::from_raw_handle(process_info.hThread) },
        }
    }

    fn spawn_suspended_test_process() -> SuspendedTestProcess {
        spawn_suspended_test_process_with_args(None)
    }

    // This ignored test is launched only inside the renderer Job Object.
    // It verifies the current process's innermost job and tries to create
    // another process, which must be rejected at the one-process limit.
    #[test]
    #[ignore = "internal helper launched by renderer_job_enforces_active_process_limit"]
    fn renderer_job_active_process_limit_child_probe() {
        use std::mem::{size_of, zeroed};

        use windows_sys::Win32::System::JobObjects::{
            JOB_OBJECT_LIMIT_ACTIVE_PROCESS, JOBOBJECT_EXTENDED_LIMIT_INFORMATION,
            JobObjectExtendedLimitInformation, QueryInformationJobObject,
        };

        let mut limits: JOBOBJECT_EXTENDED_LIMIT_INFORMATION = unsafe { zeroed() };
        let mut returned_length = 0u32;

        let queried = unsafe {
            QueryInformationJobObject(
                std::ptr::null_mut(),
                JobObjectExtendedLimitInformation,
                (&mut limits as *mut JOBOBJECT_EXTENDED_LIMIT_INFORMATION).cast(),
                size_of::<JOBOBJECT_EXTENDED_LIMIT_INFORMATION>() as u32,
                &mut returned_length,
            )
        };

        assert_ne!(
            queried, 0,
            "the helper should be able to query its current Job Object"
        );
        assert_ne!(
            limits.BasicLimitInformation.LimitFlags & JOB_OBJECT_LIMIT_ACTIVE_PROCESS,
            0,
            "the helper must be running under an active-process limit"
        );
        assert_eq!(
            limits.BasicLimitInformation.ActiveProcessLimit, 1,
            "the helper must be in the renderer's one-process job"
        );

        let executable = std::env::current_exe().expect("test executable path should be available");

        match std::process::Command::new(executable).arg("--list").spawn() {
            Err(error) => {
                assert_eq!(
                    error.raw_os_error(),
                    Some(1816),
                    "child creation should fail with ERROR_NOT_ENOUGH_QUOTA"
                );
            }
            Ok(mut child) => {
                let _ = child.kill();
                let status = child.wait().expect("unexpected child should be reaped");
                panic!(
                    "Job Object allowed a second process despite ActiveProcessLimit=1; \
                     unexpected child status: {status}"
                );
            }
        }
    }

    #[test]
    fn renderer_job_enforces_active_process_limit_for_descendants() {
        use std::os::windows::io::AsRawHandle;

        use windows_sys::Win32::{
            Foundation::WAIT_OBJECT_0,
            System::{
                JobObjects::AssignProcessToJobObject,
                Threading::{GetExitCodeProcess, ResumeThread, WaitForSingleObject},
            },
        };

        let job = RendererJobObject::new_kill_on_close()
            .expect("renderer job should be created and configured");

        let helper_args = concat!(
            "--exact ",
            "windows::job_object_tests::renderer_job_active_process_limit_child_probe ",
            "--ignored --nocapture"
        );

        let helper = spawn_suspended_test_process_with_args(Some(helper_args));

        let assigned =
            unsafe { AssignProcessToJobObject(job.handle, helper.process.as_raw_handle()) };
        assert_ne!(
            assigned, 0,
            "the suspended helper should be assigned to the renderer job"
        );

        // Start the helper only after it has joined the one-process job.
        let resumed = unsafe { ResumeThread(helper.thread.as_raw_handle()) };
        assert_ne!(
            resumed,
            u32::MAX,
            "the assigned helper thread should resume"
        );

        let waited = unsafe { WaitForSingleObject(helper.process.as_raw_handle(), 10_000) };
        assert_eq!(
            waited, WAIT_OBJECT_0,
            "the process-limit helper should finish"
        );

        let mut exit_code = u32::MAX;
        let exit_queried =
            unsafe { GetExitCodeProcess(helper.process.as_raw_handle(), &mut exit_code) };
        assert_ne!(exit_queried, 0, "helper exit code should be queryable");
        assert_eq!(
            exit_code, 0,
            "the helper should observe Windows rejecting its child process"
        );

        drop(job);
    }

    #[test]
    fn renderer_job_terminates_assigned_process_on_close() {
        use std::os::windows::io::AsRawHandle;

        use windows_sys::Win32::{
            Foundation::WAIT_OBJECT_0,
            System::{JobObjects::AssignProcessToJobObject, Threading::WaitForSingleObject},
        };

        let job = RendererJobObject::new_kill_on_close()
            .expect("renderer job should be created and configured");

        let process = spawn_suspended_test_process();
        let assigned =
            unsafe { AssignProcessToJobObject(job.handle, process.process.as_raw_handle()) };

        assert_ne!(
            assigned, 0,
            "the suspended process should be accepted by the renderer job"
        );

        // Closing the only Job Object handle must terminate its assigned process.
        drop(job);

        let process_exit = unsafe { WaitForSingleObject(process.process.as_raw_handle(), 5_000) };

        assert_eq!(
            process_exit, WAIT_OBJECT_0,
            "kill-on-close should terminate the assigned renderer process"
        );
    }

    #[test]
    fn renderer_job_enables_cpu_hard_cap() {
        use std::mem::{size_of, zeroed};

        use windows_sys::Win32::System::JobObjects::{
            JOB_OBJECT_CPU_RATE_CONTROL_ENABLE, JOB_OBJECT_CPU_RATE_CONTROL_HARD_CAP,
            JOBOBJECT_CPU_RATE_CONTROL_INFORMATION, JobObjectCpuRateControlInformation,
            QueryInformationJobObject,
        };

        let job = RendererJobObject::new_kill_on_close()
            .expect("renderer job should be created and configured");

        // SAFETY: This output structure is a plain C data structure.
        let mut limits: JOBOBJECT_CPU_RATE_CONTROL_INFORMATION = unsafe { zeroed() };
        let mut returned_length = 0u32;

        let queried = unsafe {
            QueryInformationJobObject(
                job.handle,
                JobObjectCpuRateControlInformation,
                (&mut limits as *mut JOBOBJECT_CPU_RATE_CONTROL_INFORMATION).cast(),
                size_of::<JOBOBJECT_CPU_RATE_CONTROL_INFORMATION>() as u32,
                &mut returned_length,
            )
        };

        assert_ne!(queried, 0, "CPU rate limits should be queryable");
        assert_eq!(
            limits.ControlFlags,
            JOB_OBJECT_CPU_RATE_CONTROL_ENABLE | JOB_OBJECT_CPU_RATE_CONTROL_HARD_CAP,
            "CPU hard cap should be enabled"
        );

        // SAFETY: The configured hard-cap policy stores its value in CpuRate.
        let rate = unsafe { limits.Anonymous.CpuRate };
        assert_eq!(
            rate, RENDERER_CPU_RATE_LIMIT,
            "CPU ceiling should match the configured value"
        );
    }
}

fn create_inheritable_null_stderr() -> Result<std::os::windows::io::OwnedHandle, crate::SandboxError>
{
    use std::mem::size_of;
    use std::os::windows::io::FromRawHandle;

    use windows_sys::Win32::{
        Foundation::{GENERIC_WRITE, GetLastError, INVALID_HANDLE_VALUE},
        Security::SECURITY_ATTRIBUTES,
        Storage::FileSystem::{
            CreateFileW, FILE_ATTRIBUTE_NORMAL, FILE_SHARE_READ, FILE_SHARE_WRITE, OPEN_EXISTING,
        },
    };

    let name = wide("NUL");

    let security = SECURITY_ATTRIBUTES {
        nLength: size_of::<SECURITY_ATTRIBUTES>() as u32,
        lpSecurityDescriptor: ptr::null_mut(),
        bInheritHandle: 1,
    };

    let handle = unsafe {
        CreateFileW(
            name.as_ptr(),
            GENERIC_WRITE,
            FILE_SHARE_READ | FILE_SHARE_WRITE,
            &security,
            OPEN_EXISTING,
            FILE_ATTRIBUTE_NORMAL,
            ptr::null_mut(),
        )
    };

    if handle == INVALID_HANDLE_VALUE {
        let error = unsafe { GetLastError() };
        return Err(crate::SandboxError::WindowsApiFailure {
            operation: "CreateFileW NUL stderr",
            hresult: (0x8007_0000u32 | (error & 0xffff)) as i32,
        });
    }

    Ok(unsafe { std::os::windows::io::OwnedHandle::from_raw_handle(handle) })
}

#[cfg(test)]
mod null_stderr_tests {
    use super::*;

    #[test]
    fn renderer_stderr_handle_is_inheritable() {
        use std::os::windows::io::AsRawHandle;

        use windows_sys::Win32::Foundation::{GetHandleInformation, HANDLE_FLAG_INHERIT};

        let stderr = create_inheritable_null_stderr().expect("NUL stderr handle should open");

        let mut flags = 0u32;
        let queried = unsafe { GetHandleInformation(stderr.as_raw_handle(), &mut flags) };

        assert_ne!(queried, 0);
        assert_ne!(flags & HANDLE_FLAG_INHERIT, 0);
    }
}

#[cfg(test)]
mod combined_launch_attribute_tests {
    use super::*;

    #[test]
    fn appcontainer_accepts_three_standard_handles() {
        use std::os::windows::io::AsRawHandle;

        let profile = create_or_open_renderer_profile().expect("AppContainer profile should open");

        let capabilities = windows_sys::Win32::Security::SECURITY_CAPABILITIES {
            AppContainerSid: profile.sid.as_ptr(),
            Capabilities: ptr::null_mut(),
            CapabilityCount: 0,
            Reserved: 0,
        };

        let pipes = RendererPipes::new().expect("renderer pipes should be created");

        let stderr = create_inheritable_null_stderr().expect("renderer stderr should open");

        let child_pipes = pipes.child_handles();

        let handles = [child_pipes[0], child_pipes[1], stderr.as_raw_handle()];

        let _attributes = AppContainerAttributeList::new(&capabilities, &handles)
            .expect("two process attributes with three handles should initialize");
    }
}

struct LocalFreeWideString(*mut u16);

impl Drop for LocalFreeWideString {
    fn drop(&mut self) {
        if !self.0.is_null() {
            unsafe {
                windows_sys::Win32::Foundation::LocalFree(self.0.cast());
            }
        }
    }
}

struct CoTaskMemWideString(*mut u16);

impl Drop for CoTaskMemWideString {
    fn drop(&mut self) {
        if !self.0.is_null() {
            unsafe {
                windows_sys::Win32::System::Com::CoTaskMemFree(self.0.cast());
            }
        }
    }
}

fn appcontainer_local_data_path(
    profile: &AppContainerProfile,
) -> Result<std::path::PathBuf, crate::SandboxError> {
    use std::{ffi::OsString, os::windows::ffi::OsStringExt, path::PathBuf};

    let mut sid_string = ptr::null_mut();

    let converted = unsafe {
        windows_sys::Win32::Security::Authorization::ConvertSidToStringSidW(
            profile.sid.as_ptr(),
            &mut sid_string,
        )
    };

    if converted == 0 {
        let error = unsafe { windows_sys::Win32::Foundation::GetLastError() };
        return Err(crate::SandboxError::WindowsApiFailure {
            operation: "ConvertSidToStringSidW",
            hresult: (0x8007_0000u32 | (error & 0xffff)) as i32,
        });
    }

    let sid_string = LocalFreeWideString(sid_string);

    if sid_string.0.is_null() {
        return Err(crate::SandboxError::WindowsApiFailure {
            operation: "ConvertSidToStringSidW returned null",
            hresult: 0,
        });
    }

    let mut raw_path = ptr::null_mut();

    let result = unsafe {
        windows_sys::Win32::Security::Isolation::GetAppContainerFolderPath(
            sid_string.0,
            &mut raw_path,
        )
    };

    let raw_path = CoTaskMemWideString(raw_path);

    if result != 0 {
        return Err(crate::SandboxError::WindowsApiFailure {
            operation: "GetAppContainerFolderPath",
            hresult: result,
        });
    }

    if raw_path.0.is_null() {
        return Err(crate::SandboxError::WindowsApiFailure {
            operation: "GetAppContainerFolderPath returned null",
            hresult: 0,
        });
    }

    let mut length = 0usize;

    unsafe {
        while *raw_path.0.add(length) != 0 {
            length += 1;
        }

        let units = std::slice::from_raw_parts(raw_path.0, length);
        Ok(PathBuf::from(OsString::from_wide(units)))
    }
}

fn appcontainer_local_data_base(
    appcontainer_path: &std::path::Path,
) -> Result<std::path::PathBuf, crate::SandboxError> {
    let profile_directory = appcontainer_path.parent();
    let packages_directory = profile_directory.and_then(std::path::Path::parent);
    let base_directory = packages_directory.and_then(std::path::Path::parent);

    let is_component = |path: Option<&std::path::Path>, expected: &str| {
        path.and_then(std::path::Path::file_name)
            .is_some_and(|name| name.to_string_lossy().eq_ignore_ascii_case(expected))
    };

    if !is_component(Some(appcontainer_path), "AC")
        || !is_component(profile_directory, PROFILE_NAME)
        || !is_component(packages_directory, "Packages")
    {
        return Err(crate::SandboxError::WindowsApiFailure {
            operation: "AppContainer path did not end in Packages/profile/AC",
            hresult: 0,
        });
    }

    base_directory
        .map(std::path::Path::to_path_buf)
        .ok_or(crate::SandboxError::WindowsApiFailure {
            operation: "AppContainer LOCALAPPDATA base path is missing",
            hresult: 0,
        })
}

pub struct SandboxedRenderer {
    stdin: Option<std::fs::File>,
    stdout: Option<std::fs::File>,
    _process: std::os::windows::io::OwnedHandle,
    _job: RendererJobObject,
    process_id: u32,
}

impl SandboxedRenderer {
    pub fn stdin(&mut self) -> &mut std::fs::File {
        self.stdin.as_mut().expect("renderer stdin already taken")
    }

    pub fn stdout(&mut self) -> &mut std::fs::File {
        self.stdout.as_mut().expect("renderer stdout already taken")
    }

    pub fn take_stdin(&mut self) -> Option<std::fs::File> {
        self.stdin.take()
    }

    pub fn take_stdout(&mut self) -> Option<std::fs::File> {
        self.stdout.take()
    }

    pub fn process_id(&self) -> u32 {
        self.process_id
    }

    /// Closes the renderer Job Object and waits for process termination.
    pub fn shutdown(self, timeout: std::time::Duration) -> Result<(), crate::SandboxError> {
        use std::os::windows::io::AsRawHandle;

        let SandboxedRenderer {
            stdin,
            stdout,
            _process,
            _job,
            ..
        } = self;

        drop(stdin);
        drop(stdout);

        // Closing the final Job Object handle triggers KILL_ON_JOB_CLOSE.
        drop(_job);

        let timeout_ms = timeout.as_millis().min((u32::MAX - 1) as u128) as u32;

        let result = unsafe {
            windows_sys::Win32::System::Threading::WaitForSingleObject(
                _process.as_raw_handle(),
                timeout_ms,
            )
        };

        match result {
            0 => Ok(()),
            258 => Err(crate::SandboxError::WindowsApiFailure {
                operation: "Renderer did not exit after Job Object close",
                hresult: 0x8007_05B4u32 as i32,
            }),
            u32::MAX => {
                let error = unsafe { windows_sys::Win32::Foundation::GetLastError() };

                Err(crate::SandboxError::WindowsApiFailure {
                    operation: "WaitForSingleObject renderer shutdown",
                    hresult: (0x8007_0000u32 | (error & 0xffff)) as i32,
                })
            }
            _ => Err(crate::SandboxError::WindowsApiFailure {
                operation: "Unexpected renderer wait result",
                hresult: result as i32,
            }),
        }
    }
}

pub fn spawn_renderer(
    executable: &std::path::Path,
) -> Result<SandboxedRenderer, crate::SandboxError> {
    spawn_renderer_with_mode(executable, crate::RendererLaunchMode::ResourceBroker)
}

pub fn spawn_renderer_with_mode(
    executable: &std::path::Path,
    launch_mode: crate::RendererLaunchMode,
) -> Result<SandboxedRenderer, crate::SandboxError> {
    use std::{
        ffi::OsStr,
        mem::{size_of, zeroed},
        os::windows::{
            ffi::OsStrExt,
            io::{AsRawHandle, FromRawHandle, OwnedHandle},
        },
    };

    use windows_sys::Win32::{
        Foundation::{GetLastError, HANDLE},
        Security::SECURITY_CAPABILITIES,
        System::{
            JobObjects::AssignProcessToJobObject,
            Threading::{
                CREATE_SUSPENDED, CREATE_UNICODE_ENVIRONMENT, CreateProcessW,
                EXTENDED_STARTUPINFO_PRESENT, PROCESS_INFORMATION, ResumeThread,
                STARTF_USESTDHANDLES, STARTUPINFOEXW,
            },
        },
    };

    if !executable.is_absolute() || !executable.is_file() {
        return Err(crate::SandboxError::WindowsApiFailure {
            operation: "Renderer executable path must be an existing absolute file",
            hresult: 0,
        });
    }

    let profile = create_or_open_renderer_profile()?;

    let capabilities = SECURITY_CAPABILITIES {
        AppContainerSid: profile.sid.as_ptr(),
        Capabilities: ptr::null_mut(),
        CapabilityCount: 0,
        Reserved: 0,
    };

    let pipes = RendererPipes::new()?;
    let stderr = create_inheritable_null_stderr()?;

    let child_pipes = pipes.child_handles();
    let inherited_handles: [HANDLE; 3] = [child_pipes[0], child_pipes[1], stderr.as_raw_handle()];

    let attributes = AppContainerAttributeList::new(&capabilities, &inherited_handles)?;

    let job = RendererJobObject::new_kill_on_close()?;

    let system_root =
        std::env::var_os("SystemRoot").ok_or(crate::SandboxError::WindowsApiFailure {
            operation: "SystemRoot environment variable is missing",
            hresult: 0,
        })?;

    let appcontainer_data = appcontainer_local_data_path(&profile)?;
    let local_app_data = appcontainer_local_data_base(&appcontainer_data)?;
    let temp_directory = appcontainer_data.join("Temp");

    std::fs::create_dir_all(&temp_directory).map_err(|error| {
        let code = error.raw_os_error().unwrap_or(1) as u32;
        crate::SandboxError::WindowsApiFailure {
            operation: "Create AppContainer Temp directory",
            hresult: (0x8007_0000u32 | (code & 0xffff)) as i32,
        }
    })?;

    // Keep only the required environment values, sorted alphabetically.
    let mut environment: Vec<u16> = Vec::new();

    environment.extend("LOCALAPPDATA=".encode_utf16());
    environment.extend(local_app_data.as_os_str().encode_wide());
    environment.push(0);

    environment.extend("SystemRoot=".encode_utf16());
    environment.extend(system_root.encode_wide());
    environment.push(0);

    environment.extend("TEMP=".encode_utf16());
    environment.extend(temp_directory.as_os_str().encode_wide());
    environment.push(0);

    environment.extend("TMP=".encode_utf16());
    environment.extend(temp_directory.as_os_str().encode_wide());
    environment.push(0);

    environment.extend("TMPDIR=".encode_utf16());
    environment.extend(temp_directory.as_os_str().encode_wide());
    environment.push(0);
    environment.push(0);

    let current_directory = appcontainer_data.clone();

    let current_directory: Vec<u16> = current_directory
        .as_os_str()
        .encode_wide()
        .chain(std::iter::once(0))
        .collect();

    let application_name: Vec<u16> = executable
        .as_os_str()
        .encode_wide()
        .chain(std::iter::once(0))
        .collect();

    let mut command_line = Vec::new();
    command_line.push(b'"' as u16);
    command_line.extend(executable.as_os_str().encode_wide());
    let renderer_argument = match launch_mode {
        crate::RendererLaunchMode::ResourceBroker => "\" --renderer-process",
        crate::RendererLaunchMode::DocumentTransfer => "\" --renderer-document-process",
    };
    command_line.extend(OsStr::new(renderer_argument).encode_wide());
    command_line.push(0);

    // SAFETY: STARTUPINFOEXW is a plain C structure. Zero initializes
    // optional pointer fields and flags before the required fields are set.
    let mut startup: STARTUPINFOEXW = unsafe { zeroed() };

    startup.StartupInfo.cb = size_of::<STARTUPINFOEXW>() as u32;
    startup.StartupInfo.dwFlags = STARTF_USESTDHANDLES;
    startup.StartupInfo.hStdInput = inherited_handles[0];
    startup.StartupInfo.hStdOutput = inherited_handles[1];
    startup.StartupInfo.hStdError = inherited_handles[2];
    startup.lpAttributeList = attributes.list;

    // SAFETY: All pointers refer to live, null-terminated buffers or valid
    // structures for the duration of CreateProcessW. The handle list contains
    // only the three inheritable renderer handles.
    let mut process_info: PROCESS_INFORMATION = unsafe { zeroed() };

    let created = unsafe {
        CreateProcessW(
            application_name.as_ptr(),
            command_line.as_mut_ptr(),
            ptr::null(),
            ptr::null(),
            1,
            CREATE_SUSPENDED | EXTENDED_STARTUPINFO_PRESENT | CREATE_UNICODE_ENVIRONMENT,
            environment.as_ptr().cast(),
            current_directory.as_ptr(),
            (&startup as *const STARTUPINFOEXW).cast(),
            &mut process_info,
        )
    };

    if created == 0 {
        let error = unsafe { GetLastError() };
        return Err(crate::SandboxError::WindowsApiFailure {
            operation: "CreateProcessW AppContainer renderer",
            hresult: (0x8007_0000u32 | (error & 0xffff)) as i32,
        });
    }

    let process = unsafe { OwnedHandle::from_raw_handle(process_info.hProcess) };
    let thread = unsafe { OwnedHandle::from_raw_handle(process_info.hThread) };

    // Put the suspended process in the kill-on-close job before inspecting
    // its token. If subsequent verification fails, dropping the job is an
    // additional cleanup safeguard.
    let assigned = unsafe { AssignProcessToJobObject(job.handle, process.as_raw_handle()) };

    if assigned == 0 {
        let error = unsafe { GetLastError() };

        terminate_suspended_renderer(process.as_raw_handle())?;

        return Err(crate::SandboxError::WindowsApiFailure {
            operation: "AssignProcessToJobObject",
            hresult: (0x8007_0000u32 | (error & 0xffff)) as i32,
        });
    }

    if let Err(error) =
        verify_process_is_appcontainer(process.as_raw_handle(), profile.sid.as_ptr())
    {
        terminate_suspended_renderer(process.as_raw_handle())?;
        return Err(error);
    }

    let resumed = unsafe { ResumeThread(thread.as_raw_handle()) };

    if resumed == u32::MAX {
        let error = unsafe { GetLastError() };

        terminate_suspended_renderer(process.as_raw_handle())?;

        return Err(crate::SandboxError::WindowsApiFailure {
            operation: "ResumeThread renderer",
            hresult: (0x8007_0000u32 | (error & 0xffff)) as i32,
        });
    }

    drop(thread);
    drop(pipes.child_stdin);
    drop(pipes.child_stdout);
    drop(stderr);

    Ok(SandboxedRenderer {
        stdin: Some(std::fs::File::from(pipes.parent_stdin)),
        stdout: Some(std::fs::File::from(pipes.parent_stdout)),
        _process: process,
        _job: job,
        process_id: process_info.dwProcessId,
    })
}

fn verify_process_is_appcontainer(
    process: windows_sys::Win32::Foundation::HANDLE,
    expected_sid: windows_sys::Win32::Security::PSID,
) -> Result<(), crate::SandboxError> {
    use std::mem::size_of;
    use std::os::windows::io::{AsRawHandle, FromRawHandle, OwnedHandle};

    use windows_sys::Win32::Security::{
        EqualSid, TOKEN_APPCONTAINER_INFORMATION, TokenAppContainerSid,
    };

    const TOKEN_IS_APP_CONTAINER: windows_sys::Win32::Security::TOKEN_INFORMATION_CLASS = 29;

    let mut raw_token = ptr::null_mut();

    let opened = unsafe {
        windows_sys::Win32::System::Threading::OpenProcessToken(
            process,
            windows_sys::Win32::Security::TOKEN_QUERY,
            &mut raw_token,
        )
    };

    if opened == 0 {
        let error = unsafe { windows_sys::Win32::Foundation::GetLastError() };
        return Err(crate::SandboxError::WindowsApiFailure {
            operation: "OpenProcessToken renderer",
            hresult: (0x8007_0000u32 | (error & 0xffff)) as i32,
        });
    }

    let token = unsafe { OwnedHandle::from_raw_handle(raw_token) };
    let mut is_app_container = 0u32;
    let mut returned_length = 0u32;

    let queried = unsafe {
        windows_sys::Win32::Security::GetTokenInformation(
            token.as_raw_handle(),
            TOKEN_IS_APP_CONTAINER,
            (&mut is_app_container as *mut u32).cast(),
            size_of::<u32>() as u32,
            &mut returned_length,
        )
    };

    if queried == 0 {
        let error = unsafe { windows_sys::Win32::Foundation::GetLastError() };
        return Err(crate::SandboxError::WindowsApiFailure {
            operation: "GetTokenInformation TokenIsAppContainer",
            hresult: (0x8007_0000u32 | (error & 0xffff)) as i32,
        });
    }

    if is_app_container == 0 {
        return Err(crate::SandboxError::WindowsApiFailure {
            operation: "Renderer token is not an AppContainer",
            hresult: 0,
        });
    }

    // Query the size of the AppContainer SID information.
    returned_length = 0;
    unsafe {
        windows_sys::Win32::Security::GetTokenInformation(
            token.as_raw_handle(),
            TokenAppContainerSid,
            ptr::null_mut(),
            0,
            &mut returned_length,
        );
    }

    if returned_length < size_of::<TOKEN_APPCONTAINER_INFORMATION>() as u32 {
        let error = unsafe { windows_sys::Win32::Foundation::GetLastError() };
        return Err(crate::SandboxError::WindowsApiFailure {
            operation: "GetTokenInformation TokenAppContainerSid size",
            hresult: (0x8007_0000u32 | (error & 0xffff)) as i32,
        });
    }

    // usize-backed storage guarantees alignment for the returned structure.
    let word_size = size_of::<usize>();
    let byte_length = returned_length as usize;
    let word_count = byte_length.div_ceil(word_size);
    let mut storage = vec![0usize; word_count];
    let buffer_length = (storage.len() * word_size) as u32;

    let queried = unsafe {
        windows_sys::Win32::Security::GetTokenInformation(
            token.as_raw_handle(),
            TokenAppContainerSid,
            storage.as_mut_ptr().cast(),
            buffer_length,
            &mut returned_length,
        )
    };

    if queried == 0 {
        let error = unsafe { windows_sys::Win32::Foundation::GetLastError() };
        return Err(crate::SandboxError::WindowsApiFailure {
            operation: "GetTokenInformation TokenAppContainerSid",
            hresult: (0x8007_0000u32 | (error & 0xffff)) as i32,
        });
    }

    if returned_length < size_of::<TOKEN_APPCONTAINER_INFORMATION>() as u32 {
        return Err(crate::SandboxError::WindowsApiFailure {
            operation: "TokenAppContainerSid returned an undersized structure",
            hresult: 0,
        });
    }

    // The returned SID pointer refers to storage owned by this buffer.
    let information = unsafe { &*storage.as_ptr().cast::<TOKEN_APPCONTAINER_INFORMATION>() };

    if information.TokenAppContainer.is_null()
        || unsafe { EqualSid(information.TokenAppContainer, expected_sid) } == 0
    {
        return Err(crate::SandboxError::WindowsApiFailure {
            operation: "Renderer AppContainer SID does not match the Katz profile",
            hresult: 0,
        });
    }

    Ok(())
}

fn terminate_suspended_renderer(
    process: std::os::windows::io::RawHandle,
) -> Result<(), crate::SandboxError> {
    use windows_sys::Win32::{
        Foundation::GetLastError,
        System::Threading::{INFINITE, TerminateProcess, WaitForSingleObject},
    };

    let handle = process as windows_sys::Win32::Foundation::HANDLE;

    let terminated = unsafe { TerminateProcess(handle, 1) };

    if terminated == 0 {
        let error = unsafe { GetLastError() };

        let waited = unsafe { WaitForSingleObject(handle, INFINITE) };

        if waited != 0 {
            return Err(crate::SandboxError::WindowsApiFailure {
                operation: "TerminateProcess suspended renderer",
                hresult: (0x8007_0000u32 | (error & 0xffff)) as i32,
            });
        }

        return Ok(());
    }

    let waited = unsafe { WaitForSingleObject(handle, INFINITE) };

    if waited != 0 {
        let error = unsafe { GetLastError() };

        return Err(crate::SandboxError::WindowsApiFailure {
            operation: "WaitForSingleObject terminated renderer",
            hresult: (0x8007_0000u32 | (error & 0xffff)) as i32,
        });
    }

    Ok(())
}
