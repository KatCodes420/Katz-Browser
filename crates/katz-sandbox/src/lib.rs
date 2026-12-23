//! Operating-system sandboxing for untrusted Katz renderer processes.
//!
//! This crate intentionally does not inherit the workspace lint configuration.
//! Unsafe code is denied by default and will be permitted only in narrowly
//! scoped, reviewed platform-specific modules.

#![deny(unsafe_code)]

use std::fmt;

/// Failure to establish the required renderer sandbox.
#[derive(Clone, Debug, Eq, PartialEq)]
pub enum SandboxError {
    /// The current platform backend has not been implemented.
    BackendNotImplemented {
        platform: &'static str,
    },

    /// This platform requires the parent to apply restrictions at process creation.
    ParentMustApplyAtProcessCreation {
        platform: &'static str,
    },

    WindowsApiFailure {
        operation: &'static str,
        hresult: i32,
    },

    LinuxSandboxFailure {
        detail: String,
    },

    UnexpectedNullSid {
        operation: &'static str,
    },
}

/// Selects a supported renderer process entry point.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum RendererLaunchMode {
    /// Existing resource-broker process mode.
    ResourceBroker,
    /// Dedicated top-level document-transfer process mode.
    DocumentTransfer,
}

impl fmt::Display for SandboxError {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::BackendNotImplemented { platform } => {
                write!(
                    formatter,
                    "renderer sandbox is not implemented for {platform}"
                )
            }
            Self::ParentMustApplyAtProcessCreation { platform } => {
                write!(
                    formatter,
                    "the {platform} renderer sandbox must be applied by the parent at process creation"
                )
            }
            Self::WindowsApiFailure { operation, hresult } => {
                write!(
                    formatter,
                    "{operation} failed with HRESULT 0x{:08X}",
                    *hresult as u32
                )
            }
            Self::LinuxSandboxFailure { detail } => {
                write!(formatter, "Linux renderer sandbox setup failed: {detail}")
            }
            Self::UnexpectedNullSid { operation } => {
                write!(formatter, "{operation} returned a null SID")
            }
        }
    }
}

impl std::error::Error for SandboxError {}

/// Apply the mandatory renderer sandbox to the current process.
///
/// This deliberately fails until a platform backend has been implemented.
/// Callers must not continue with untrusted content after this function fails.
pub fn apply_renderer_sandbox() -> Result<(), SandboxError> {
    #[cfg(target_os = "windows")]
    {
        return Err(SandboxError::ParentMustApplyAtProcessCreation {
            platform: "windows",
        });
    }

    #[cfg(target_os = "linux")]
    {
        return linux::apply_renderer_sandbox().map_err(|error| {
            SandboxError::LinuxSandboxFailure {
                detail: error.to_string(),
            }
        });
    }

    #[cfg(not(any(target_os = "windows", target_os = "linux")))]
    {
        Err(SandboxError::BackendNotImplemented {
            platform: std::env::consts::OS,
        })
    }
}

/// Owns the optional delegated cgroup used to constrain one Linux renderer.
#[cfg(target_os = "linux")]
pub struct RendererCgroup {
    inner: linux::RendererCgroup,
}

#[cfg(target_os = "linux")]
impl RendererCgroup {
    /// Prepare a renderer cgroup when `KATZ_RENDERER_CGROUP_ROOT` is configured.
    ///
    /// The configured root must be an empty cgroup v2 domain cgroup with CPU
    /// and memory controllers already enabled for child cgroups.
    /// This method does not modify the parent hierarchy or controller settings.
    pub fn prepare_from_env() -> std::io::Result<Option<Self>> {
        linux::RendererCgroup::prepare_from_env().map(|group| group.map(|inner| Self { inner }))
    }

    /// Remove the renderer cgroup after its process has exited.
    pub fn cleanup(&mut self) -> std::io::Result<()> {
        self.inner.cleanup()
    }
}

/// Build a Linux renderer command with a mapped user namespace and optional cgroup.
///
/// Requires util-linux `unshare`/`setpriv`, setuid `newuidmap`/`newgidmap`,
/// and subordinate-ID delegation for the browser user. The command fails
/// closed if those facilities cannot establish the required mappings.
#[cfg(target_os = "linux")]
pub fn renderer_command(
    executable: &std::path::Path,
    renderer_args: &[&str],
    cgroup: Option<&RendererCgroup>,
) -> std::io::Result<std::process::Command> {
    linux::renderer_command(executable, renderer_args, cgroup.map(|group| &group.inner))
}

#[cfg(all(test, not(target_os = "linux")))]
mod tests {
    use super::*;

    #[cfg(not(any(target_os = "windows", target_os = "linux")))]
    #[test]
    fn unimplemented_backend_fails_closed() {
        assert_eq!(
            apply_renderer_sandbox(),
            Err(SandboxError::BackendNotImplemented {
                platform: std::env::consts::OS,
            })
        );
    }

    #[cfg(target_os = "windows")]
    #[test]
    fn windows_requires_parent_process_creation_restrictions() {
        assert_eq!(
            apply_renderer_sandbox(),
            Err(SandboxError::ParentMustApplyAtProcessCreation {
                platform: "windows",
            })
        );
    }
}

#[cfg(target_os = "linux")]
#[allow(unsafe_code)]
mod linux;

#[cfg(target_os = "windows")]
#[allow(unsafe_code)]
mod windows;

#[cfg(target_os = "windows")]
pub use windows::{
    AppContainerProfile, SandboxedRenderer, create_or_open_renderer_profile, spawn_renderer,
    spawn_renderer_with_mode,
};

#[cfg(all(test, target_os = "windows"))]
mod windows_profile_tests {
    use super::*;

    #[test]
    fn renderer_profile_can_be_created_and_reopened() {
        let first = create_or_open_renderer_profile()
            .expect("renderer AppContainer profile should be created");

        let second = create_or_open_renderer_profile()
            .expect("existing renderer AppContainer profile should reopen");

        drop(first);
        drop(second);
    }
}
