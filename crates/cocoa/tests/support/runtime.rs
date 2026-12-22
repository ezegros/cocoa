//! Private project and real QuickJS runtime for provider integration tests.

use std::{collections::BTreeMap, error::Error, fs, sync::Arc, time::Duration};

use cocoa_core::engine::Limits;
use cocoa_quickjs::{FeedbackLimits, QuickJsOptions};
use cocoa_tools::{CodingLimits, LocalConfiguration, LocalEnvironment, ProjectEnvironment};

pub fn private_directory() -> std::io::Result<tempfile::TempDir> {
    let mut builder = tempfile::Builder::new();
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        builder.permissions(fs::Permissions::from_mode(0o700));
    }
    builder.tempdir()
}

pub async fn local_environment(
    root: std::path::PathBuf,
) -> Result<Arc<ProjectEnvironment>, Box<dyn Error>> {
    Ok(Arc::new(ProjectEnvironment::new(
        LocalEnvironment::new(
            LocalConfiguration {
                working_directory: root.clone(),
                shell: "/bin/bash".into(),
                environment: BTreeMap::from([("PATH".into(), "/usr/bin:/bin".into())]),
                output_directory: root.clone(),
            },
            CodingLimits {
                file_bytes: 1024 * 1024,
                observed_bytes: 2 * 1024 * 1024,
                observations: 32,
                processes: 2,
                captured_output_bytes: 65536,
                retained_output_bytes: 1024 * 1024,
                preview_lines: 200,
                default_timeout: Duration::from_secs(3),
            },
        )
        .await?,
        Some(root),
    )?))
}

pub fn limits() -> Limits {
    Limits {
        input_bytes: 8192,
        output_bytes: 128 * 1024,
        record_bytes: 512 * 1024,
        context_bytes: 1024 * 1024,
        pending_operations: 4,
        stall_timeout: Duration::from_secs(10),
        settlement_timeout: Duration::from_secs(2),
        shutdown_timeout: Duration::from_secs(2),
    }
}

pub fn quickjs_options() -> QuickJsOptions {
    QuickJsOptions {
        memory_bytes: 16 * 1024 * 1024,
        stack_bytes: 256 * 1024,
        feedback: FeedbackLimits {
            output_bytes: 128 * 1024,
            printed_bytes: 64 * 1024,
            error_bytes: 2048,
            print_calls: 16,
        },
    }
}
