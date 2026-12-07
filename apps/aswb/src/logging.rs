//! Startup logging: `env_logger` over stderr, `RUST_LOG` to change what it
//! records (`debug`, `info,aswb_native=warn`, …).

/// Installs the logger. Called first so every start-up warning is recorded.
pub fn install() {
    env_logger::Builder::from_env(env_logger::Env::default().default_filter_or("info")).init();
}
