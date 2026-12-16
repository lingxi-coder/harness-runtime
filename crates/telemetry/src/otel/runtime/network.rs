//! OTLP transport construction for desktop and opted-in mobile builds.
use super::{duration_ms, remember_built_http_client};
use crate::otel::config::{OtlpExporterConfig, OtlpProtocol, Signal};
use opentelemetry_otlp::{
    Compression, Protocol as OtlpWireProtocol, WithExportConfig, WithHttpConfig,
};
use std::{collections::HashMap, fs, thread, time::Duration};

pub(super) fn build_metric_exporter(
    config: &OtlpExporterConfig,
) -> Result<opentelemetry_otlp::MetricExporter, String> {
    match config.protocol {
        OtlpProtocol::Grpc => {
            let mut builder = opentelemetry_otlp::MetricExporter::builder().with_tonic();
            builder = apply_grpc_export_config(builder, config)?;
            builder.build().map_err(|err| err.to_string())
        }
        OtlpProtocol::HttpProtobuf | OtlpProtocol::HttpJson => {
            let mut builder = opentelemetry_otlp::MetricExporter::builder().with_http();
            builder = apply_http_export_config(builder, config)?;
            builder.build().map_err(|err| err.to_string())
        }
    }
}

pub(super) fn build_log_exporter(
    config: &OtlpExporterConfig,
) -> Result<opentelemetry_otlp::LogExporter, String> {
    match config.protocol {
        OtlpProtocol::Grpc => {
            let mut builder = opentelemetry_otlp::LogExporter::builder().with_tonic();
            builder = apply_grpc_export_config(builder, config)?;
            builder.build().map_err(|err| err.to_string())
        }
        OtlpProtocol::HttpProtobuf | OtlpProtocol::HttpJson => {
            let mut builder = opentelemetry_otlp::LogExporter::builder().with_http();
            builder = apply_http_export_config(builder, config)?;
            builder.build().map_err(|err| err.to_string())
        }
    }
}

pub(super) fn build_span_exporter(
    config: &OtlpExporterConfig,
) -> Result<opentelemetry_otlp::SpanExporter, String> {
    match config.protocol {
        OtlpProtocol::Grpc => {
            let mut builder = opentelemetry_otlp::SpanExporter::builder().with_tonic();
            builder = apply_grpc_export_config(builder, config)?;
            builder.build().map_err(|err| err.to_string())
        }
        OtlpProtocol::HttpProtobuf | OtlpProtocol::HttpJson => {
            let mut builder = opentelemetry_otlp::SpanExporter::builder().with_http();
            builder = apply_http_export_config(builder, config)?;
            builder.build().map_err(|err| err.to_string())
        }
    }
}

fn apply_http_export_config<T>(mut builder: T, config: &OtlpExporterConfig) -> Result<T, String>
where
    T: WithExportConfig + WithHttpConfig,
{
    config.check_process_headers()?;
    if let Some(endpoint) = normalize_http_endpoint(config)? {
        builder = builder.with_endpoint(endpoint);
    }
    builder = builder.with_protocol(protocol_for(config.protocol));
    if let Some(timeout_ms) = config.timeout_ms {
        builder = builder.with_timeout(duration_ms(timeout_ms));
    }
    if !config.headers.is_empty() {
        builder = builder.with_headers(
            config
                .headers
                .clone()
                .into_iter()
                .collect::<HashMap<_, _>>(),
        );
    }
    if compression_from_config(config.compression.as_deref())?.is_some() {
        return Err(
            "OTLP HTTP compression is not supported on the Rust-1.82-compatible OpenTelemetry line"
                .to_string(),
        );
    }
    builder = builder.with_http_client(build_http_client(config)?);
    Ok(builder)
}

fn apply_grpc_export_config<T>(mut builder: T, config: &OtlpExporterConfig) -> Result<T, String>
where
    T: WithExportConfig + opentelemetry_otlp::WithTonicConfig,
{
    config.check_process_headers()?;
    if let Some(endpoint) = normalize_grpc_endpoint(config) {
        builder = builder.with_endpoint(endpoint);
    }
    builder = builder.with_protocol(OtlpWireProtocol::Grpc);
    if let Some(timeout_ms) = config.timeout_ms {
        builder = builder.with_timeout(duration_ms(timeout_ms));
    }
    if !config.headers.is_empty() {
        builder = builder.with_metadata(metadata_from_headers(&config.headers)?);
    }
    if let Some(compression) = compression_from_config(config.compression.as_deref())? {
        builder = builder.with_compression(compression);
    }
    if let Some(tls) = build_tonic_tls_config(config)? {
        builder = builder.with_tls_config(tls);
    }
    Ok(builder)
}

fn build_http_client(config: &OtlpExporterConfig) -> Result<reqwest::blocking::Client, String> {
    let client = if tokio::runtime::Handle::try_current().is_ok() {
        let config = config.clone();
        thread::Builder::new()
            .name("lingxi-otel-http-init".into())
            .spawn(move || build_http_client_blocking(&config))
            .map_err(|_| "failed to spawn OTLP HTTP initialization worker".to_string())?
            .join()
            .map_err(|_| "OTLP HTTP initialization worker failed".to_string())??
    } else {
        build_http_client_blocking(config)?
    };
    // Remember on the caller thread. The init worker's locals die with it.
    remember_built_http_client(&client);
    Ok(client)
}

fn build_http_client_blocking(
    config: &OtlpExporterConfig,
) -> Result<reqwest::blocking::Client, String> {
    let timeout = otlp_timeout(config);
    let mut builder = reqwest::blocking::Client::builder()
        .timeout(timeout)
        .connect_timeout(timeout);
    if config.insecure {
        builder = builder.danger_accept_invalid_certs(true);
    }
    if let Some(path) = &config.certificate {
        let cert = fs::read(path)
            .map_err(|err| format!("failed to read OTLP CA certificate `{path}`: {err}"))?;
        let cert = reqwest::Certificate::from_pem(&cert).map_err(|err| err.to_string())?;
        builder = builder.add_root_certificate(cert);
    }
    match (&config.client_certificate, &config.client_key) {
        (Some(cert_path), Some(key_path)) => {
            let cert = fs::read(cert_path).map_err(|err| {
                format!("failed to read OTLP client certificate `{cert_path}`: {err}")
            })?;
            let key = fs::read(key_path)
                .map_err(|err| format!("failed to read OTLP client key `{key_path}`: {err}"))?;
            let mut pem = cert;
            pem.push(b'\n');
            pem.extend(key);
            let identity = reqwest::Identity::from_pem(&pem).map_err(|err| err.to_string())?;
            builder = builder.identity(identity);
        }
        (None, None) => {}
        _ => {
            return Err(
                "OTLP HTTP mTLS requires both client certificate and client key paths".to_string(),
            );
        }
    }
    builder.build().map_err(|err| err.to_string())
}

fn build_tonic_tls_config(
    config: &OtlpExporterConfig,
) -> Result<Option<tonic::transport::ClientTlsConfig>, String> {
    let needs_tls = config
        .endpoint
        .as_deref()
        .is_some_and(|endpoint| endpoint.starts_with("https://"));
    if !needs_tls && config.certificate.is_none() && config.client_certificate.is_none() {
        return Ok(None);
    }

    let mut tls = tonic::transport::ClientTlsConfig::new();
    if let Some(endpoint) = &config.endpoint {
        if let Ok(url) = reqwest::Url::parse(endpoint) {
            if let Some(host) = url.host_str() {
                tls = tls.domain_name(host.to_string());
            }
        }
    }
    if let Some(path) = &config.certificate {
        let cert = fs::read(path)
            .map_err(|err| format!("failed to read OTLP CA certificate `{path}`: {err}"))?;
        tls = tls.ca_certificate(tonic::transport::Certificate::from_pem(cert));
    }
    match (&config.client_certificate, &config.client_key) {
        (Some(cert_path), Some(key_path)) => {
            let cert = fs::read(cert_path).map_err(|err| {
                format!("failed to read OTLP client certificate `{cert_path}`: {err}")
            })?;
            let key = fs::read(key_path)
                .map_err(|err| format!("failed to read OTLP client key `{key_path}`: {err}"))?;
            tls = tls.identity(tonic::transport::Identity::from_pem(cert, key));
        }
        (None, None) => {}
        _ => {
            return Err(
                "OTLP gRPC mTLS requires both client certificate and client key paths".to_string(),
            );
        }
    }
    Ok(Some(tls))
}

fn metadata_from_headers(
    headers: &std::collections::BTreeMap<String, String>,
) -> Result<tonic::metadata::MetadataMap, String> {
    let mut metadata = tonic::metadata::MetadataMap::new();
    for (key, value) in headers {
        let metadata_key: tonic::metadata::AsciiMetadataKey = key
            .parse()
            .map_err(|err| format!("invalid OTLP gRPC metadata key `{key}`: {err}"))?;
        let parsed = value
            .parse()
            .map_err(|err| format!("invalid OTLP gRPC metadata value for `{key}`: {err}"))?;
        metadata.insert(metadata_key, parsed);
    }
    Ok(metadata)
}

fn protocol_for(protocol: OtlpProtocol) -> OtlpWireProtocol {
    match protocol {
        OtlpProtocol::Grpc => OtlpWireProtocol::Grpc,
        OtlpProtocol::HttpProtobuf => OtlpWireProtocol::HttpBinary,
        OtlpProtocol::HttpJson => OtlpWireProtocol::HttpJson,
    }
}

fn compression_from_config(raw: Option<&str>) -> Result<Option<Compression>, String> {
    match raw.map(str::trim).filter(|s| !s.is_empty()) {
        None => Ok(None),
        Some("none") => Ok(None),
        Some("gzip") => Ok(Some(Compression::Gzip)),
        Some(other) => Err(format!("unsupported OTLP compression `{other}`")),
    }
}

pub(super) fn normalize_http_endpoint(
    config: &OtlpExporterConfig,
) -> Result<Option<String>, String> {
    let Some(endpoint) = config.endpoint.clone() else {
        return Ok(None);
    };
    let mut url = reqwest::Url::parse(&endpoint).map_err(|err| err.to_string())?;
    if !config.endpoint_is_signal_specific {
        let suffix = match config.signal {
            Signal::Metrics => "/v1/metrics",
            Signal::Logs => "/v1/logs",
            Signal::Traces => "/v1/traces",
        };
        url.set_path(&format!("{}{suffix}", url.path().trim_end_matches('/')));
    }
    Ok(Some(url.to_string()))
}

pub(super) fn normalize_grpc_endpoint(config: &OtlpExporterConfig) -> Option<String> {
    let Some(endpoint) = config.endpoint.clone() else {
        return None;
    };
    if config.insecure && endpoint.starts_with("https://") {
        Some(format!("http://{}", &endpoint["https://".len()..]))
    } else {
        Some(endpoint)
    }
}

/// `OTEL_EXPORTER_OTLP_TIMEOUT` when set, otherwise the OTLP spec default.
fn otlp_timeout(config: &OtlpExporterConfig) -> Duration {
    config
        .timeout_ms
        .map(duration_ms)
        .unwrap_or(Duration::from_secs(10))
}
