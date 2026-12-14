use opentelemetry_proto::{
    tonic::{
        collector::metrics::v1::ExportMetricsServiceRequest, logs::v1::LogsData,
        trace::v1::TracesData,
    },
    transform::{
        common::tonic::ResourceAttributesWithSchema, logs::tonic::group_logs_by_resource_and_scope,
        trace::tonic::group_spans_by_resource_and_scope,
    },
};
use opentelemetry_sdk::{
    Resource,
    error::{OTelSdkError, OTelSdkResult},
    logs::{LogBatch, LogExporter},
    metrics::{Temporality, data::ResourceMetrics, exporter::PushMetricExporter},
    trace::{SpanData, SpanExporter},
};
use std::{
    fs::{File, OpenOptions},
    io::{self, Write},
    os::unix::fs::OpenOptionsExt,
    path::Path,
    sync::Mutex,
    time::Duration,
};
use ureq::http::Uri;

#[derive(Debug)]
enum Destination {
    File(Mutex<File>),
    Http(Uri, ureq::Agent),
}

#[derive(Debug)]
pub(super) struct Exporter {
    destination: Destination,
    resource: ResourceAttributesWithSchema,
}

impl Exporter {
    pub(super) fn file(path: &Path) -> io::Result<Self> {
        let file = OpenOptions::new()
            .write(true)
            .create_new(true)
            .mode(0o600)
            .open(path)
            .map_err(|error| {
                io::Error::new(error.kind(), format!("{}: {error}", path.display()))
            })?;
        Ok(Self {
            destination: Destination::File(Mutex::new(file)),
            resource: ResourceAttributesWithSchema::default(),
        })
    }

    pub(super) fn http(endpoint: &str, signal: &str) -> io::Result<Self> {
        let invalid = || {
            io::Error::new(
                io::ErrorKind::InvalidInput,
                "telemetry requires an HTTP or HTTPS OTLP endpoint",
            )
        };
        let mut uri: Uri = endpoint.parse().map_err(|_| invalid())?;
        if !matches!(uri.scheme_str(), Some("http" | "https")) || uri.host().is_none() {
            return Err(invalid());
        }
        if signal != "traces" || uri.path() == "/" {
            let base = uri.path().strip_suffix("/v1/traces").unwrap_or(uri.path());
            let mut path = format!("{}/v1/{signal}", base.trim_end_matches('/'));
            if let Some(query) = uri.query() {
                path.push('?');
                path.push_str(query);
            }
            let mut parts = uri.into_parts();
            parts.path_and_query = Some(path.parse().map_err(|_| invalid())?);
            uri = Uri::from_parts(parts).map_err(|_| invalid())?;
        }
        let config = ureq::Agent::config_builder()
            .timeout_global(Some(Duration::from_secs(3)))
            .max_redirects(0)
            .max_redirects_will_error(true)
            .build();
        Ok(Self {
            destination: Destination::Http(uri, config.into()),
            resource: ResourceAttributesWithSchema::default(),
        })
    }

    fn send(&self, signal: &str, payload: impl serde::Serialize) -> OTelSdkResult {
        let result = serde_json::to_vec(&payload)
            .map_err(io::Error::other)
            .and_then(|bytes| self.write(bytes));
        if let Err(error) = result {
            log::warn!("could not export OTLP {signal}: {error}");
            return Err(OTelSdkError::InternalFailure(error.to_string()));
        }
        Ok(())
    }

    fn write(&self, mut bytes: Vec<u8>) -> io::Result<()> {
        match &self.destination {
            Destination::File(file) => {
                bytes.push(b'\n');
                file.lock().unwrap().write_all(&bytes)
            }
            Destination::Http(uri, agent) => {
                let response = agent
                    .post(uri.clone())
                    .header("content-type", "application/json")
                    .send(&bytes)
                    .map_err(io::Error::other)?;
                if !response.status().is_success() {
                    return Err(io::Error::other(format!(
                        "OTLP endpoint returned {}",
                        response.status()
                    )));
                }
                Ok(())
            }
        }
    }
}

impl SpanExporter for Exporter {
    async fn export(&self, batch: Vec<SpanData>) -> OTelSdkResult {
        if batch.is_empty() {
            return Ok(());
        }
        let payload = TracesData {
            resource_spans: group_spans_by_resource_and_scope(batch, &self.resource),
        };
        self.send("traces", payload)
    }

    fn set_resource(&mut self, resource: &Resource) {
        self.resource = resource.into();
    }
}

impl LogExporter for Exporter {
    async fn export(&self, batch: LogBatch<'_>) -> OTelSdkResult {
        let resource_logs = group_logs_by_resource_and_scope(&batch, &self.resource);
        if resource_logs.is_empty() {
            return Ok(());
        }
        self.send("logs", LogsData { resource_logs })
    }

    fn set_resource(&mut self, resource: &Resource) {
        self.resource = resource.into();
    }
}

impl PushMetricExporter for Exporter {
    async fn export(&self, metrics: &ResourceMetrics) -> OTelSdkResult {
        self.send("metrics", ExportMetricsServiceRequest::from(metrics))
    }

    fn force_flush(&self) -> OTelSdkResult {
        Ok(())
    }

    fn shutdown_with_timeout(&self, _timeout: Duration) -> OTelSdkResult {
        Ok(())
    }

    fn temporality(&self) -> Temporality {
        Temporality::Cumulative
    }
}
