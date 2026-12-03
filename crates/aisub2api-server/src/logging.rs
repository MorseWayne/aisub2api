use aisub2api_config::settings::LogConfig;
use tracing_subscriber::filter::{LevelFilter, Targets};
use tracing_subscriber::layer::Layered;
use tracing_subscriber::{EnvFilter, Layer, Registry, reload};

type RuntimeFilter = Layered<Targets, EnvFilter, Registry>;

#[derive(Clone)]
pub struct LogFilter(reload::Handle<RuntimeFilter, Registry>);

impl LogFilter {
    pub fn layer(config: &LogConfig) -> (impl Layer<Registry> + use<>, Self) {
        let (layer, handle) = reload::Layer::new(build_filter(config));
        (layer, Self(handle))
    }

    pub(crate) fn update(&self, config: &LogConfig) -> Result<(), reload::Error> {
        self.0.reload(build_filter(config))
    }
}

fn build_filter(log_config: &LogConfig) -> RuntimeFilter {
    let base = EnvFilter::try_from_default_env().unwrap_or_else(|_| {
        let level = &log_config.level;
        EnvFilter::new(level)
    });

    let mut filter = base
        .add_directive("hickory_proto=warn".parse().expect("valid filter"))
        .add_directive("hickory_resolver=warn".parse().expect("valid filter"))
        .add_directive("hyper=warn".parse().expect("valid filter"))
        .add_directive("hyper_util=warn".parse().expect("valid filter"))
        .add_directive("reqwest=warn".parse().expect("valid filter"))
        .add_directive("tower_http=info".parse().expect("valid filter"));
    // A span-specific RUST_LOG directive can override a target's EnvFilter
    // level. Gate raw targets independently so disabling them also stops old streams.
    let mut raw_targets = Targets::new().with_default(LevelFilter::TRACE);
    for (target, enabled) in [
        ("aisub2api::raw_payload", log_config.raw_api_payloads),
        ("aisub2api::raw_sse", log_config.raw_sse_events),
    ] {
        if enabled {
            filter = filter.add_directive(format!("{target}=info").parse().expect("valid filter"));
        } else {
            raw_targets = raw_targets.with_target(target, LevelFilter::OFF);
        }
    }
    filter.and_then(raw_targets)
}

#[cfg(test)]
mod tests {
    use super::*;
    use tracing_subscriber::layer::SubscriberExt;

    #[test]
    fn existing_raw_callsites_follow_reloaded_switches() {
        let mut config = LogConfig::default();
        let (layer, handle) = LogFilter::layer(&config);
        tracing::subscriber::with_default(Registry::default().with(layer), || {
            let enabled = || {
                (
                    tracing::enabled!(target: "aisub2api::raw_payload", tracing::Level::INFO),
                    tracing::enabled!(target: "aisub2api::raw_sse", tracing::Level::INFO),
                )
            };
            assert_eq!(enabled(), (false, false));
            config.level = "warn".into();
            config.raw_sse_events = true;
            handle.update(&config).unwrap();
            assert_eq!(enabled(), (false, true));
            config.raw_api_payloads = true;
            config.raw_sse_events = false;
            handle.update(&config).unwrap();
            assert_eq!(enabled(), (true, false));
        });
    }
}
