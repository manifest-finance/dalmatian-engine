//! JSON log lines for log processors.
//!
//! Each event becomes one line:
//!
//! ```json
//! {"timestamp":"2026-10-06T02:06:10.329Z","level":"error","message":"...","target":"openzeppelin_monitor::...","span":"process_new_blocks","metadata":{"error":"..."}}
//! ```
//!
//! A log processor that turns these lines into alerts can read a
//! string `level` and `message`, treat `crit` as more urgent than `error`, and
//! use `metadata.error` as the summary when it is a string. Levels are always
//! lowercase, so a processor or a log filter can compare them
//! exactly.
//!
//! tracing has no `crit` level. An `error!` event carrying `crit = true` is
//! written as `crit`: `tracing::error!(crit = true, error = %e, "...")`. The
//! field is ignored at any other level, so `crit` is always a subset of `error`.

use chrono::{SecondsFormat, Utc};
use serde_json::{Map, Value};
use std::fmt;
use tracing::{
	field::{Field, Visit},
	Event, Level, Subscriber,
};
use tracing_subscriber::{
	fmt::{format::Writer, FmtContext, FormatEvent, FormatFields},
	registry::LookupSpan,
};

/// The field that promotes an `error!` event to `crit`.
pub const CRIT_FIELD: &str = "crit";

/// Longest message or string field value, in bytes. Some container log
/// drivers split a stdout line over 16 KB into several events, none of them valid
/// JSON, so a log filter would not match a split error line.
/// Capping each value keeps ordinary lines whole.
const MAX_VALUE_BYTES: usize = 4096;

/// Cuts `s` to at most `MAX_VALUE_BYTES` on a char boundary, marking the cut.
fn cap(mut s: String) -> String {
	if s.len() > MAX_VALUE_BYTES {
		let mut end = MAX_VALUE_BYTES - '…'.len_utf8();
		while !s.is_char_boundary(end) {
			end -= 1;
		}
		s.truncate(end);
		s.push('…');
	}
	s
}

/// Formats each event as a single-line JSON object.
pub struct JsonFormatter;

impl<S, N> FormatEvent<S, N> for JsonFormatter
where
	S: Subscriber + for<'a> LookupSpan<'a>,
	N: for<'a> FormatFields<'a> + 'static,
{
	fn format_event(
		&self,
		ctx: &FmtContext<'_, S, N>,
		mut writer: Writer<'_>,
		event: &Event<'_>,
	) -> fmt::Result {
		let mut visitor = JsonVisitor::default();
		event.record(&mut visitor);

		let meta = event.metadata();
		let mut line = Map::new();
		line.insert(
			"timestamp".into(),
			Utc::now()
				.to_rfc3339_opts(SecondsFormat::Millis, true)
				.into(),
		);
		line.insert(
			"level".into(),
			level_name(meta.level(), visitor.crit).into(),
		);
		line.insert("message".into(), visitor.message.unwrap_or_default().into());
		// Events bridged from the `log` crate arrive with target "log"; the real
		// target is in their `log.target` field.
		let target = visitor
			.log_target
			.take()
			.unwrap_or_else(|| meta.target().to_string());
		line.insert("target".into(), target.into());
		if let Some(scope) = ctx.event_scope() {
			let names: Vec<&str> = scope.from_root().map(|span| span.name()).collect();
			line.insert("span".into(), names.join(":").into());
		}
		if !visitor.fields.is_empty() {
			line.insert("metadata".into(), Value::Object(visitor.fields));
		}

		writeln!(writer, "{}", Value::Object(line))
	}
}

/// The `level` value written for an event.
pub fn level_name(level: &Level, crit: bool) -> &'static str {
	match *level {
		Level::ERROR => {
			if crit {
				"crit"
			} else {
				"error"
			}
		}
		Level::WARN => "warn",
		Level::INFO => "info",
		Level::DEBUG => "debug",
		Level::TRACE => "trace",
	}
}

/// Collects an event's fields: `message` and `crit` apart, the rest as metadata.
/// The `log.*` fields tracing-log adds to bridged `log` events are dropped, except
/// `log.target`, which replaces the bridge's "log" target.
#[derive(Default)]
struct JsonVisitor {
	message: Option<String>,
	crit: bool,
	log_target: Option<String>,
	fields: Map<String, Value>,
}

impl JsonVisitor {
	fn insert(&mut self, field: &Field, value: Value) {
		let value = match value {
			Value::String(s) => Value::String(cap(s)),
			other => other,
		};
		if field.name() == "message" {
			self.message = Some(match value {
				Value::String(s) => s,
				other => other.to_string(),
			});
		} else if field.name() == "log.target" {
			if let Value::String(s) = value {
				self.log_target = Some(s);
			}
		} else if !field.name().starts_with("log.") {
			self.fields.insert(field.name().to_string(), value);
		}
	}
}

impl Visit for JsonVisitor {
	fn record_bool(&mut self, field: &Field, value: bool) {
		if field.name() == CRIT_FIELD {
			self.crit = value;
		} else {
			self.insert(field, value.into());
		}
	}

	fn record_i64(&mut self, field: &Field, value: i64) {
		self.insert(field, value.into());
	}

	fn record_u64(&mut self, field: &Field, value: u64) {
		self.insert(field, value.into());
	}

	fn record_f64(&mut self, field: &Field, value: f64) {
		self.insert(field, value.into());
	}

	fn record_str(&mut self, field: &Field, value: &str) {
		self.insert(field, value.into());
	}

	fn record_error(&mut self, field: &Field, value: &(dyn std::error::Error + 'static)) {
		self.insert(field, value.to_string().into());
	}

	// `%value` fields and the formatted message arrive here; fmt::Arguments
	// Debug-prints as the plain formatted string.
	fn record_debug(&mut self, field: &Field, value: &dyn fmt::Debug) {
		self.insert(field, format!("{:?}", value).into());
	}
}

#[cfg(test)]
mod tests {
	use super::*;
	use std::{
		io,
		sync::{Arc, Mutex},
	};
	use tracing_subscriber::{fmt::MakeWriter, prelude::*};

	#[derive(Clone, Default)]
	struct Buffer(Arc<Mutex<Vec<u8>>>);

	impl io::Write for Buffer {
		fn write(&mut self, buf: &[u8]) -> io::Result<usize> {
			self.0.lock().unwrap().extend_from_slice(buf);
			Ok(buf.len())
		}

		fn flush(&mut self) -> io::Result<()> {
			Ok(())
		}
	}

	impl<'a> MakeWriter<'a> for Buffer {
		type Writer = Buffer;

		fn make_writer(&'a self) -> Self::Writer {
			self.clone()
		}
	}

	/// Runs `f` under a JSON subscriber and returns each line it wrote, parsed.
	fn capture(f: impl FnOnce()) -> Vec<Value> {
		let buffer = Buffer::default();
		let subscriber = tracing_subscriber::registry().with(
			tracing_subscriber::fmt::layer()
				.event_format(JsonFormatter)
				.with_writer(buffer.clone()),
		);
		tracing::subscriber::with_default(subscriber, f);
		let out = String::from_utf8(buffer.0.lock().unwrap().clone()).unwrap();
		out.lines()
			.map(|l| serde_json::from_str(l).expect("every line is one JSON object"))
			.collect()
	}

	#[test]
	fn error_line_has_lowercase_level_and_top_level_message() {
		let lines = capture(|| {
			tracing::error!(
				error = "rpc timeout",
				block = 42u64,
				"Failed to process block\nretrying"
			);
		});
		assert_eq!(lines.len(), 1);
		let line = &lines[0];
		assert_eq!(line["level"], "error");
		assert_eq!(line["message"], "Failed to process block\nretrying");
		assert_eq!(line["metadata"]["error"], "rpc timeout");
		assert_eq!(line["metadata"]["block"], 42);
		assert!(line["timestamp"].is_string());
		assert!(line["target"].as_str().unwrap().contains("json"));
	}

	#[test]
	fn crit_field_promotes_error_to_crit_and_is_not_metadata() {
		let lines = capture(|| {
			tracing::error!(crit = true, "Network watcher stopped");
		});
		assert_eq!(lines[0]["level"], "crit");
		assert!(lines[0].get("metadata").is_none());
	}

	#[test]
	fn crit_field_is_ignored_below_error() {
		let lines = capture(|| {
			tracing::warn!(crit = true, "Slow RPC");
			tracing::error!(crit = false, "Not critical");
		});
		assert_eq!(lines[0]["level"], "warn");
		assert_eq!(lines[1]["level"], "error");
	}

	#[test]
	fn info_line_is_not_error() {
		let lines = capture(|| {
			tracing::info!(count = 3, "Processing blocks");
		});
		assert_eq!(lines[0]["level"], "info");
		assert_eq!(lines[0]["message"], "Processing blocks");
	}

	#[test]
	fn display_and_error_fields_become_strings() {
		let err = io::Error::other("boom");
		let lines = capture(|| {
			let e: &(dyn std::error::Error + 'static) = &err;
			tracing::error!(error = e, network = %"ethereum_mainnet", "Failed");
		});
		assert_eq!(lines[0]["metadata"]["error"], "boom");
		assert_eq!(lines[0]["metadata"]["network"], "ethereum_mainnet");
	}

	#[test]
	fn span_names_are_joined_root_first() {
		let lines = capture(|| {
			let outer = tracing::info_span!("process_new_blocks");
			let _o = outer.enter();
			let inner = tracing::info_span!("filter");
			let _i = inner.enter();
			tracing::error!("inside");
		});
		assert_eq!(lines[0]["span"], "process_new_blocks:filter");
	}

	// error.rs log_error passes both `message = ...` and a format string.
	#[test]
	fn explicit_message_field_is_kept() {
		let lines = capture(|| {
			tracing::error!(message = "explicit detail", trace_id = %"t1", "Error occurred");
		});
		assert_eq!(lines[0]["message"], "explicit detail");
		assert_eq!(lines[0]["metadata"]["trace_id"], "t1");
	}

	#[test]
	fn log_crate_events_keep_their_target_without_bridge_fields() {
		let lines = capture(|| {
			tracing::event!(
				target: "log",
				Level::ERROR,
				{ log.target = "hyper::client", log.module_path = "hyper::client::pool", log.line = 12u64 },
				"connection reset"
			);
		});
		assert_eq!(lines[0]["target"], "hyper::client");
		assert_eq!(lines[0]["message"], "connection reset");
		assert!(lines[0].get("metadata").is_none());
	}

	#[test]
	fn long_values_are_capped_on_a_char_boundary() {
		let long = "é".repeat(MAX_VALUE_BYTES);
		let lines = capture(|| {
			tracing::error!(error = %long, "{}", long);
		});
		for value in [&lines[0]["message"], &lines[0]["metadata"]["error"]] {
			let s = value.as_str().unwrap();
			assert!(s.len() <= MAX_VALUE_BYTES);
			assert!(s.ends_with('…'));
		}
	}

	#[test]
	fn level_names() {
		assert_eq!(level_name(&Level::ERROR, true), "crit");
		assert_eq!(level_name(&Level::ERROR, false), "error");
		assert_eq!(level_name(&Level::WARN, true), "warn");
		assert_eq!(level_name(&Level::DEBUG, false), "debug");
		assert_eq!(level_name(&Level::TRACE, false), "trace");
	}
}
