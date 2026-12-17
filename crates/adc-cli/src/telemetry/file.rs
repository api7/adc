//! Writes spans as OTLP JSON Lines, a simple local debugging aid.
//!
//! Each line is one batch in the OTLP JSON encoding, which has the same shape
//! as the `TracesData` object the OpenTelemetry file exporter specification
//! asks for. Production setups send OTLP to a collector instead.

use std::fs::{File, OpenOptions};
use std::io::Write;
use std::path::Path;
use std::sync::Mutex;

use opentelemetry_proto::tonic::collector::trace::v1::ExportTraceServiceRequest;
use opentelemetry_proto::transform::common::tonic::ResourceAttributesWithSchema;
use opentelemetry_proto::transform::trace::tonic::group_spans_by_resource_and_scope;
use opentelemetry_sdk::Resource;
use opentelemetry_sdk::error::{OTelSdkError, OTelSdkResult};
use opentelemetry_sdk::trace::{SpanData, SpanExporter};

#[derive(Debug)]
pub(crate) struct FileSpanExporter {
    file: Mutex<File>,
    resource: Resource,
}

impl FileSpanExporter {
    /// Appends to `path`. A missing file is created with owner only
    /// permissions, and an existing regular file is restricted to the owner
    /// too. Any other kind of file is rejected.
    pub(crate) fn create(path: &Path) -> std::io::Result<Self> {
        let mut options = OpenOptions::new();
        options.create(true).append(true);
        // Debug level spans carry request bodies, so only the owner may read.
        #[cfg(unix)]
        {
            use std::os::unix::fs::OpenOptionsExt;
            options.mode(0o600);
            // A FIFO without a reader fails to open instead of blocking.
            options.custom_flags(libc::O_NONBLOCK);
        }
        let file = options.open(path)?;
        let metadata = file.metadata()?;
        if !metadata.is_file() {
            return Err(std::io::Error::new(
                std::io::ErrorKind::InvalidInput,
                "trace file must be a regular file",
            ));
        }
        // `mode` above applies to a new file only.
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            if metadata.permissions().mode() & 0o077 != 0 {
                file.set_permissions(std::fs::Permissions::from_mode(0o600))?;
            }
        }
        Ok(Self {
            file: Mutex::new(file),
            resource: Resource::builder_empty().build(),
        })
    }

    fn write(&self, batch: Vec<SpanData>) -> OTelSdkResult {
        let resource = ResourceAttributesWithSchema::from(&self.resource);
        let request = ExportTraceServiceRequest {
            resource_spans: group_spans_by_resource_and_scope(batch, &resource),
        };
        let mut line = serde_json::to_string(&request)
            .map_err(|error| OTelSdkError::InternalFailure(error.to_string()))?;
        line.push('\n');
        let mut file = self
            .file
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        file.write_all(line.as_bytes())
            .and_then(|()| file.flush())
            .map_err(|error| OTelSdkError::InternalFailure(error.to_string()))
    }
}

impl SpanExporter for FileSpanExporter {
    async fn export(&self, batch: Vec<SpanData>) -> OTelSdkResult {
        self.write(batch)
    }

    fn set_resource(&mut self, resource: &Resource) {
        self.resource = resource.clone();
    }
}

#[cfg(test)]
mod tests {
    use opentelemetry_sdk::trace::SpanExporter as _;
    use serde_json::Value;

    use super::FileSpanExporter;
    use crate::telemetry::testing::Export;

    /// A path next to the test executable, so it follows `CARGO_TARGET_DIR`.
    fn scratch(name: &str) -> std::path::PathBuf {
        let dir = std::env::current_exe().unwrap().parent().unwrap().join("telemetry-file-tests");
        std::fs::create_dir_all(&dir).unwrap();
        dir.join(format!("{}-{name}.jsonl", std::process::id()))
    }

    fn two_spans() -> Vec<opentelemetry_sdk::trace::SpanData> {
        let export = Export::start();
        tracing::info_span!(
            adc_sdk::ADC_TASK_SPAN_NAME,
            adc.task = "sync",
            otel.name = "adc sync"
        )
        .in_scope(|| {
            tracing::info_span!("http_request", ok = true).in_scope(|| {});
        });
        export.spans()
    }

    #[tokio::test]
    async fn each_batch_is_one_parsable_line() {
        let path = scratch("lines");
        let exporter = FileSpanExporter::create(&path).unwrap();
        let spans = two_spans();

        exporter.export(spans.clone()).await.unwrap();
        exporter.export(spans).await.unwrap();

        let text = std::fs::read_to_string(&path).unwrap();
        let lines: Vec<_> = text.lines().collect();
        assert_eq!(lines.len(), 2, "{text}");
        for line in lines {
            let value: Value = serde_json::from_str(line).unwrap();
            assert_eq!(
                value["resourceSpans"][0]["scopeSpans"][0]["spans"]
                    .as_array()
                    .unwrap()
                    .len(),
                2
            );
        }
        std::fs::remove_file(path).unwrap();
    }

    #[tokio::test]
    async fn ids_and_numbers_follow_the_otlp_json_encoding() {
        let path = scratch("encoding");
        let exporter = FileSpanExporter::create(&path).unwrap();
        exporter.export(two_spans()).await.unwrap();

        let value: Value =
            serde_json::from_str(std::fs::read_to_string(&path).unwrap().trim()).unwrap();
        let span = &value["resourceSpans"][0]["scopeSpans"][0]["spans"][0];
        assert_eq!(span["traceId"].as_str().unwrap().len(), 32);
        assert_eq!(span["spanId"].as_str().unwrap().len(), 16);
        assert!(
            span["traceId"]
                .as_str()
                .unwrap()
                .chars()
                .all(|c| c.is_ascii_hexdigit())
        );
        assert!(
            span["startTimeUnixNano"].is_string(),
            "int64 is a decimal string"
        );
        assert!(span["kind"].is_number(), "enums are integers");
        std::fs::remove_file(path).unwrap();
    }

    #[cfg(unix)]
    #[test]
    fn the_file_is_private_to_its_owner() {
        use std::os::unix::fs::PermissionsExt;
        let path = scratch("mode");
        let _ = std::fs::remove_file(&path);
        FileSpanExporter::create(&path).unwrap();
        let mode = std::fs::metadata(&path).unwrap().permissions().mode();
        assert_eq!(mode & 0o777, 0o600);
        std::fs::remove_file(path).unwrap();
    }

    #[cfg(unix)]
    #[test]
    fn an_existing_file_is_made_private_and_keeps_its_content() {
        use std::os::unix::fs::PermissionsExt;
        let path = scratch("existing");
        std::fs::write(&path, "kept\n").unwrap();
        std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o644)).unwrap();

        FileSpanExporter::create(&path).unwrap();

        let mode = std::fs::metadata(&path).unwrap().permissions().mode();
        assert_eq!(mode & 0o777, 0o600);
        assert_eq!(std::fs::read_to_string(&path).unwrap(), "kept\n");
        std::fs::remove_file(path).unwrap();
    }

    #[cfg(unix)]
    #[test]
    fn a_device_is_rejected_and_keeps_its_mode() {
        use std::os::unix::fs::PermissionsExt;
        let dev_null = std::path::Path::new("/dev/null");
        let before = std::fs::metadata(dev_null).unwrap().permissions().mode();

        let error = FileSpanExporter::create(dev_null).unwrap_err();

        assert_eq!(error.kind(), std::io::ErrorKind::InvalidInput);

        assert_eq!(std::fs::metadata(dev_null).unwrap().permissions().mode(), before);
    }

    #[cfg(unix)]
    #[test]
    fn a_fifo_without_reader_is_rejected_without_blocking() {
        let path = scratch("fifo");
        let c_path = std::ffi::CString::new(path.to_str().unwrap()).unwrap();
        let _ = std::fs::remove_file(&path);
        assert_eq!(unsafe { libc::mkfifo(c_path.as_ptr(), 0o600) }, 0);

        let (tx, rx) = std::sync::mpsc::channel();
        let target = path.clone();
        std::thread::spawn(move || {
            let _ = tx.send(FileSpanExporter::create(&target).is_err());
        });
        let rejected = rx.recv_timeout(std::time::Duration::from_secs(5));

        std::fs::remove_file(path).unwrap();
        assert_eq!(rejected, Ok(true));
    }

    #[test]
    fn a_path_that_cannot_be_created_is_an_error() {
        assert!(
            FileSpanExporter::create(std::path::Path::new("/nonexistent-dir/x/trace.jsonl"))
                .is_err()
        );
    }
}
