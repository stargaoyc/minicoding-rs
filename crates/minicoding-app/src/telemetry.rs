//! 统一日志与 `OpenTelemetry` (`OTel`) 可观测性初始化入口（合并自原 `cli/otel_init.rs` 与 `server/otel_init.rs`）。
//!
//! 单一事实来源，服务 `minicoding` CLI、`minicoding serve`（HTTP/SSE & ACP）与 `minicoding-tui` 三端：
//! - **所有终端日志一律写入 `stderr`**（`.with_writer(std::io::stderr)`），绝不污染 `stdout`
//!   （保护 `--acp` NDJSON 协议帧、`exec --output json`、`review --output json` 与 `session export`）；
//! - `OTEL_EXPORTER_OTLP_ENDPOINT` 配置且启用 `otel` feature 时安装 OTLP HTTP layer，
//!   并在 [`TracingGuard`] Drop 时优雅 flush/shutdown；初始化失败自动降级本地 fmt 日志；
//! - `Server` / `Tui` 模式启用按天轮转文件日志（`~/.minicoding/logs/{server,tui}.log`），
//!   目录不可写时降级不阻塞启动；`Tui` 模式关闭 `stderr` 输出避免破坏 alternate screen。

use tracing_subscriber::layer::SubscriberExt;
use tracing_subscriber::util::SubscriberInitExt;

/// `service.name` 资源属性值（server 入口，与 CLI `minicoding` 区分便于 Jaeger/OTel 过滤）。
pub const SERVICE_NAME_SERVER: &str = "minicoding-server";
/// `service.name` 资源属性值（TUI 入口）。
pub const SERVICE_NAME_TUI: &str = "minicoding-tui";

/// 统一遥测运行模式。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum TelemetryMode {
    /// CLI 入口：`service.name = "minicoding"`，仅 `stderr` + 可选 OTLP。
    Cli,
    /// Server 入口：`service.name = "minicoding-server"`，`stderr` + `server.log` 7 天轮转 + 可选 OTLP。
    #[cfg(feature = "serve")]
    Server,
    /// TUI 入口：`service.name = "minicoding-tui"`，静默 `stderr` + `tui.log` 3 天轮转 + 可选 OTLP。
    #[cfg(feature = "tui")]
    Tui,
}

impl TelemetryMode {
    #[cfg(feature = "otel")]
    const fn service_name(self) -> &'static str {
        match self {
            Self::Cli => minicoding_core::otel::SERVICE_NAME,
            #[cfg(feature = "serve")]
            Self::Server => SERVICE_NAME_SERVER,
            #[cfg(feature = "tui")]
            Self::Tui => SERVICE_NAME_TUI,
        }
    }

    const fn emit_stderr(self) -> bool {
        match self {
            Self::Cli => true,
            #[cfg(feature = "serve")]
            Self::Server => true,
            #[cfg(feature = "tui")]
            Self::Tui => false,
        }
    }

    #[cfg(any(feature = "serve", feature = "tui"))]
    const fn log_file_spec(self) -> Option<(&'static str, usize)> {
        match self {
            Self::Cli => None,
            #[cfg(feature = "serve")]
            Self::Server => Some(("server.log", 7)),
            #[cfg(feature = "tui")]
            Self::Tui => Some(("tui.log", 3)),
        }
    }
}

/// 遥测生命周期守卫：Drop 时优雅 flush `OTel` exporter 与异步文件日志 worker。
#[must_use = "drop guard flushes OTLP exporter and rolling file log worker"]
pub struct TracingGuard {
    #[cfg(feature = "otel")]
    _otel: Option<OtelProviderGuard>,
    #[cfg(any(feature = "serve", feature = "tui"))]
    _file: Option<tracing_appender::non_blocking::WorkerGuard>,
}

#[cfg(feature = "otel")]
struct OtelProviderGuard {
    provider: opentelemetry_sdk::trace::SdkTracerProvider,
}

#[cfg(feature = "otel")]
impl Drop for OtelProviderGuard {
    fn drop(&mut self) {
        if let Err(e) = self.provider.shutdown() {
            eprintln!("warn: OTLP shutdown 失败: {e:?}");
        }
    }
}

/// 按运行模式初始化全局 `tracing` subscriber，返回需持有至进程退出前的 [`TracingGuard`]。
#[must_use]
pub fn init_tracing(mode: TelemetryMode, verbose: bool) -> Option<TracingGuard> {
    let env_filter = if verbose {
        tracing_subscriber::EnvFilter::new("debug")
    } else {
        tracing_subscriber::EnvFilter::try_from_default_env()
            .unwrap_or_else(|_| tracing_subscriber::EnvFilter::new("info"))
    };

    #[cfg(feature = "otel")]
    let otel_provider = if minicoding_core::otel::otlp_endpoint_configured() {
        match build_otlp_provider(mode.service_name()) {
            Ok(p) => Some(p),
            Err(e) => {
                eprintln!("warn: OTLP 初始化失败，降级为本地 fmt 日志: {e}");
                None
            }
        }
    } else {
        None
    };

    #[cfg(feature = "otel")]
    let otel_layer = otel_provider.as_ref().map(|provider| {
        use opentelemetry::trace::TracerProvider as _;
        let tracer = provider.tracer(mode.service_name());
        tracing_opentelemetry::OpenTelemetryLayer::new(tracer)
    });

    // 显式绑定 `std::io::stderr`：杜绝任何日志写入 `stdout` 破坏 ACP NDJSON / `--output json` / `session export` 协议流。
    let stderr_layer = mode.emit_stderr().then(|| {
        tracing_subscriber::fmt::layer()
            .with_target(false)
            .with_writer(std::io::stderr)
    });

    #[cfg(any(feature = "serve", feature = "tui"))]
    let (file_layer, file_guard) = build_rolling_file_layer(mode.log_file_spec());

    #[cfg(all(feature = "otel", any(feature = "serve", feature = "tui")))]
    let _ = tracing_subscriber::registry()
        .with(otel_layer)
        .with(stderr_layer)
        .with(file_layer)
        .with(env_filter)
        .try_init();

    #[cfg(all(feature = "otel", not(any(feature = "serve", feature = "tui"))))]
    let _ = tracing_subscriber::registry()
        .with(otel_layer)
        .with(stderr_layer)
        .with(env_filter)
        .try_init();

    #[cfg(all(not(feature = "otel"), any(feature = "serve", feature = "tui")))]
    let _ = tracing_subscriber::registry()
        .with(stderr_layer)
        .with(file_layer)
        .with(env_filter)
        .try_init();

    #[cfg(all(not(feature = "otel"), not(any(feature = "serve", feature = "tui"))))]
    let _ = tracing_subscriber::registry()
        .with(stderr_layer)
        .with(env_filter)
        .try_init();

    #[cfg(feature = "otel")]
    let otel_guard = otel_provider.map(|provider| OtelProviderGuard { provider });

    #[cfg(all(feature = "otel", any(feature = "serve", feature = "tui")))]
    if otel_guard.is_none() && file_guard.is_none() {
        return None;
    }

    #[cfg(all(feature = "otel", not(any(feature = "serve", feature = "tui"))))]
    if otel_guard.is_none() {
        return None;
    }

    #[cfg(all(not(feature = "otel"), any(feature = "serve", feature = "tui")))]
    if file_guard.is_none() {
        return None;
    }

    #[cfg(all(not(feature = "otel"), not(any(feature = "serve", feature = "tui"))))]
    {
        None
    }

    #[cfg(any(feature = "otel", feature = "serve", feature = "tui"))]
    Some(TracingGuard {
        #[cfg(feature = "otel")]
        _otel: otel_guard,
        #[cfg(any(feature = "serve", feature = "tui"))]
        _file: file_guard,
    })
}

#[cfg(any(feature = "serve", feature = "tui"))]
type RollingFileLayer<S> = tracing_subscriber::fmt::Layer<
    S,
    tracing_subscriber::fmt::format::DefaultFields,
    tracing_subscriber::fmt::format::Format,
    tracing_appender::non_blocking::NonBlocking,
>;

/// 构建按天轮转文件日志层（失败降级返回 `(None, None)`，不阻塞进程启动）。
#[cfg(any(feature = "serve", feature = "tui"))]
fn build_rolling_file_layer<S>(
    spec: Option<(&'static str, usize)>,
) -> (
    Option<RollingFileLayer<S>>,
    Option<tracing_appender::non_blocking::WorkerGuard>,
)
where
    S: tracing::Subscriber + for<'a> tracing_subscriber::registry::LookupSpan<'a>,
{
    let Some((file_prefix, max_files)) = spec else {
        return (None, None);
    };
    let Ok(home) = minicoding_core::paths::minicoding_home() else {
        eprintln!("warn: 无法解析配置目录，跳过文件日志");
        return (None, None);
    };
    let log_dir = home.join("logs");
    if std::fs::create_dir_all(log_dir.as_std_path()).is_err() {
        eprintln!("warn: 无法创建日志目录，跳过文件日志");
        return (None, None);
    }
    match tracing_appender::rolling::RollingFileAppender::builder()
        .rotation(tracing_appender::rolling::Rotation::DAILY)
        .filename_prefix(file_prefix)
        .max_log_files(max_files.max(1))
        .build(log_dir)
    {
        Ok(appender) => {
            let (writer, guard) = tracing_appender::non_blocking(appender);
            let layer = tracing_subscriber::fmt::layer()
                .with_target(false)
                .with_ansi(false)
                .with_writer(writer);
            (Some(layer), Some(guard))
        }
        Err(e) => {
            eprintln!("warn: 日志轮转初始化失败({e})，跳过文件日志");
            (None, None)
        }
    }
}

/// 构建 OTLP HTTP `SdkTracerProvider`（带资源属性与采样策略）。
#[cfg(feature = "otel")]
fn build_otlp_provider(
    service_name: &'static str,
) -> Result<opentelemetry_sdk::trace::SdkTracerProvider, Box<dyn std::error::Error + Send + Sync>> {
    use minicoding_core::otel::Sampler;
    use opentelemetry::KeyValue;
    use opentelemetry_sdk::Resource;
    use opentelemetry_sdk::trace::Sampler as SdkSampler;

    let hostname = std::env::var("HOSTNAME")
        .or_else(|_| std::env::var("COMPUTERNAME"))
        .unwrap_or_else(|_| "unknown".into());
    let resource = Resource::builder()
        .with_attributes([
            KeyValue::new("service.name", service_name),
            KeyValue::new("service.version", env!("CARGO_PKG_VERSION")),
            KeyValue::new("host.name", hostname),
        ])
        .build();

    let sampler = match Sampler::from_env() {
        Sampler::AlwaysOn => SdkSampler::AlwaysOn,
        Sampler::TraceIdRatio(ratio) => SdkSampler::TraceIdRatioBased(ratio),
    };

    let exporter = opentelemetry_otlp::SpanExporter::builder()
        .with_http()
        .build()
        .map_err(|e| format!("OTLP exporter build 失败: {e:?}"))?;

    Ok(opentelemetry_sdk::trace::SdkTracerProvider::builder()
        .with_batch_exporter(exporter)
        .with_sampler(sampler)
        .with_resource(resource)
        .build())
}
