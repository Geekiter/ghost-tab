use std::sync::OnceLock;

/// Log verbosity level controlled by the `GHOST_TAB_LOG` environment variable.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
pub enum LogLevel {
    Error = 0,
    Warn = 1,
    Info = 2,
    Debug = 3,
}

impl LogLevel {
    /// Parses a `GHOST_TAB_LOG` value, defaulting to `Warn` for quiet production operation.
    pub fn parse(raw: &str) -> Self {
        match raw.trim().to_ascii_lowercase().as_str() {
            "error" | "off" | "none" | "0" => Self::Error,
            "warn" | "warning" => Self::Warn,
            "info" => Self::Info,
            "debug" | "trace" | "1" | "true" => Self::Debug,
            _ => Self::Warn,
        }
    }
}

/// Returns the cached process-wide log level from `GHOST_TAB_LOG` (default: `Warn`).
pub fn current_log_level() -> LogLevel {
    static LEVEL: OnceLock<LogLevel> = OnceLock::new();
    *LEVEL.get_or_init(|| {
        std::env::var("GHOST_TAB_LOG")
            .map(|v| LogLevel::parse(&v))
            .unwrap_or(LogLevel::Warn)
    })
}

/// Returns true when a message at `level` should be emitted to stderr.
#[inline]
pub fn log_enabled(level: LogLevel) -> bool {
    level <= current_log_level()
}

#[macro_export]
macro_rules! log_debug {
    ($($arg:tt)*) => {
        if $crate::logging::log_enabled($crate::logging::LogLevel::Debug) {
            eprintln!("[ghost-tab] {}", format_args!($($arg)*));
        }
    };
}

#[macro_export]
macro_rules! log_warn {
    ($($arg:tt)*) => {
        if $crate::logging::log_enabled($crate::logging::LogLevel::Warn) {
            eprintln!("[ghost-tab] WARN: {}", format_args!($($arg)*));
        }
    };
}

#[macro_export]
macro_rules! log_error {
    ($($arg:tt)*) => {
        if $crate::logging::log_enabled($crate::logging::LogLevel::Error) {
            eprintln!("[ghost-tab] ERROR: {}", format_args!($($arg)*));
        }
    };
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_log_levels_with_quiet_default() {
        assert_eq!(LogLevel::parse("debug"), LogLevel::Debug);
        assert_eq!(LogLevel::parse("1"), LogLevel::Debug);
        assert_eq!(LogLevel::parse("info"), LogLevel::Info);
        assert_eq!(LogLevel::parse("warn"), LogLevel::Warn);
        assert_eq!(LogLevel::parse("error"), LogLevel::Error);
        assert_eq!(LogLevel::parse("unknown"), LogLevel::Warn);
    }
}
