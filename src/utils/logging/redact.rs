//! Removes credentials from URLs in log output.
//!
//! RPC providers put API keys in the URL: Alchemy and Infura in the path
//! (`/v2/<key>`), others in the query string or userinfo. Our own messages and
//! third-party errors (reqwest's `error sending request for url (...)`) print
//! those URLs verbatim, and log lines leave the host. Every line is
//! passed through [`redact_urls`] before it is written, keeping only the scheme,
//! host and port.

use lazy_static::lazy_static;
use regex::{Captures, Regex};
use std::borrow::Cow;
use tracing::Subscriber;
use tracing_subscriber::{
	fmt::{format::Writer, FmtContext, FormatEvent, FormatFields},
	registry::LookupSpan,
};

/// Replaces whatever part of a URL may hold a credential.
pub const REDACTED: &str = "<redacted>";

/// Punctuation our messages put right after a URL: `'...'`, `(...)`, `[...]`,
/// a list separator or the end of a sentence. Kept as-is after redaction.
const TRAILING: &[char] = &[')', ']', '\'', ',', '.', ';', ':', '>'];

lazy_static! {
	// The scheme and everything up to whitespace, a double quote, a backslash
	// (a JSON escape) or a control character (an ANSI escape). There is no
	// word boundary before the scheme: JSON writes a newline as `\n`, so a URL
	// starting a line follows the letter `n`. Brackets, parentheses and single
	// quotes do not end the match, since a path or password can contain them.
	static ref URL: Regex = Regex::new(r#"(?i)(?:https?|wss?)://[^\s"\\\x00-\x1f]*"#).unwrap();

	// A host and optional port that are safe to keep: a hostname or an
	// `[ipv6]` literal (with an optional zone id).
	static ref HOST_PORT: Regex =
		Regex::new(r"(?i)^(?:[a-z0-9.\-]+|\[[0-9a-z:.%]+\])(?::[0-9]+)?$").unwrap();
}

/// Returns `text` with each http(s)/ws(s) URL reduced to its scheme, host and
/// port.
///
/// Userinfo, up to the last `@` before the path, is dropped. An empty or bare
/// `/` path is kept; any other path, query or fragment becomes `/<redacted>`.
/// When what remains of the authority is not a plain host and port (a
/// truncated `user:password`, a template placeholder), everything after the
/// scheme becomes `<redacted>`. A truncated `user:password` whose password is
/// all digits reads as a host and port and is kept.
pub fn redact_urls(text: &str) -> Cow<'_, str> {
	URL.replace_all(text, |caps: &Captures| redact_url(&caps[0]))
}

fn redact_url(token: &str) -> String {
	if is_redacted(token) {
		return token.to_string();
	}
	let url = token.trim_end_matches(TRAILING);
	let trailing = &token[url.len()..];
	// TRAILING has no `/`, so trimming never reaches into `://`.
	let (scheme, after) = url.split_at(url.find("://").map_or(0, |i| i + 3));
	let (authority, rest) = after.split_at(after.find(['/', '?', '#']).unwrap_or(after.len()));
	let host_port = authority.rsplit_once('@').map_or(authority, |(_, h)| h);

	if !HOST_PORT.is_match(host_port) {
		format!("{}{}{}", scheme, REDACTED, trailing)
	} else if rest.is_empty() || rest == "/" {
		format!("{}{}{}{}", scheme, host_port, rest, trailing)
	} else {
		format!("{}{}/{}{}", scheme, host_port, REDACTED, trailing)
	}
}

/// Whether `token` is already in redacted form (`scheme://<redacted>` or
/// `scheme://host[:port]/<redacted>`, plus trailing punctuation), so redacting
/// text twice leaves it unchanged. Without this the `>` of `<redacted>` reads
/// as trailing punctuation and a second pass appends another one.
fn is_redacted(token: &str) -> bool {
	let Some(end) = token.find(REDACTED).map(|i| i + REDACTED.len()) else {
		return false;
	};
	let (head, tail) = token.split_at(end);
	if !tail.chars().all(|c| TRAILING.contains(&c)) {
		return false;
	}
	let Some(after) = head.find("://").map(|i| &head[i + 3..]) else {
		return false;
	};
	after == REDACTED
		|| after
			.strip_suffix(REDACTED)
			.and_then(|a| a.strip_suffix('/'))
			.is_some_and(|host_port| HOST_PORT.is_match(host_port))
}

/// Wraps an event formatter and redacts URLs in each line it writes.
pub struct RedactingFormatter<T> {
	inner: T,
}

impl<T> RedactingFormatter<T> {
	pub fn new(inner: T) -> Self {
		Self { inner }
	}
}

impl<S, N, T> FormatEvent<S, N> for RedactingFormatter<T>
where
	S: Subscriber + for<'a> LookupSpan<'a>,
	N: for<'a> FormatFields<'a> + 'static,
	T: FormatEvent<S, N>,
{
	fn format_event(
		&self,
		ctx: &FmtContext<'_, S, N>,
		mut writer: Writer<'_>,
		event: &tracing::Event<'_>,
	) -> std::fmt::Result {
		let mut buf = String::new();
		self.inner.format_event(ctx, Writer::new(&mut buf), event)?;
		write!(writer, "{}", redact_urls(&buf))
	}
}

#[cfg(test)]
mod tests {
	use super::*;
	use crate::utils::logging::json::JsonFormatter;
	use std::{
		io,
		sync::{Arc, Mutex},
	};
	use tracing_subscriber::{fmt, fmt::MakeWriter, prelude::*};

	const KEY: &str = "AbCdEf0123456789xyz";

	#[test]
	fn test_redacts_alchemy_key_in_reqwest_error() {
		let line = format!(
			"error sending request for url (https://avax-mainnet.g.alchemy.com/v2/{})",
			KEY
		);
		assert_eq!(
			redact_urls(&line),
			"error sending request for url (https://avax-mainnet.g.alchemy.com/<redacted>)"
		);
	}

	#[test]
	fn test_redacts_rotation_message() {
		let line = format!(
			"URL rotation failed: No fallback URLs available. Current active: 'https://avax-mainnet.g.alchemy.com/v2/{}', Fallbacks checked: [\"https://eth.example.com/v3/{}\"]",
			KEY, KEY
		);
		let redacted = redact_urls(&line);
		assert!(!redacted.contains(KEY), "{}", redacted);
		assert!(redacted.contains("'https://avax-mainnet.g.alchemy.com/<redacted>'"));
		assert!(redacted.contains("[\"https://eth.example.com/<redacted>\"]"));
	}

	#[test]
	fn test_redacts_query_userinfo_and_ws() {
		let line = format!(
			"a https://rpc.example.com?apikey={k} b wss://user:{k}@node.example.com:8546/ws c http://u:{k}@host.example.com",
			k = KEY
		);
		let redacted = redact_urls(&line);
		assert!(!redacted.contains(KEY), "{}", redacted);
		assert_eq!(
			redacted,
			"a https://rpc.example.com/<redacted> b wss://node.example.com:8546/<redacted> c http://host.example.com"
		);
	}

	#[test]
	fn test_redacts_url_after_word_character() {
		// JSON escapes a newline or tab as `\n` / `\t`, and an ANSI colour code
		// ends in `m`, so the URL can follow a word character directly.
		for prefix in [r"failed:\n", r"a\t", "\x1b[2m", "rpc_url_"] {
			let line = format!("{}https://avax-mainnet.g.alchemy.com/v2/{}", prefix, KEY);
			assert_eq!(
				redact_urls(&line),
				format!("{}https://avax-mainnet.g.alchemy.com/<redacted>", prefix)
			);
		}
	}

	#[test]
	fn test_redacts_malformed_userinfo() {
		let cases = [
			// truncated before `@host`, as `json::cap` can leave it
			(format!("https://user:{}", KEY), "https://<redacted>"),
			(format!("https://user:123{}", KEY), "https://<redacted>"),
			// unencoded `@` in the password
			(
				format!("https://u:p@ss{}@host.example.com/x", KEY),
				"https://host.example.com/<redacted>",
			),
			// unencoded `/` in the password
			(
				format!("https://u:pa/ss{}@host.example.com", KEY),
				"https://<redacted>",
			),
			// unencoded `(` in the password
			(
				format!("https://u:p(w{}@eth-mainnet.g.alchemy.com/v2/{}", KEY, KEY),
				"https://eth-mainnet.g.alchemy.com/<redacted>",
			),
		];
		for (line, expected) in cases {
			assert_eq!(redact_urls(&line), expected, "{}", line);
		}
	}

	#[test]
	fn test_redacts_ipv6_host() {
		let line = format!("http://[::1]:8545/v2/{}", KEY);
		assert_eq!(redact_urls(&line), "http://[::1]:8545/<redacted>");
	}

	#[test]
	fn test_redacts_whole_url_when_host_is_not_a_hostname() {
		for url in [
			format!("https://{{network}}.g.alchemy.com/v2/{}", KEY),
			format!("https://${{HOST}}/v2/{}", KEY),
			format!("https://_node.example.com/v2/{}", KEY),
			format!("https:///v2/{}", KEY),
		] {
			assert_eq!(redact_urls(&url), "https://<redacted>", "{}", url);
		}
	}

	#[test]
	fn test_redacts_ipv6_zone_id() {
		let line = format!("http://[fe80::1%25eth0]:8545/v2/{}", KEY);
		assert_eq!(
			redact_urls(&line),
			"http://[fe80::1%25eth0]:8545/<redacted>"
		);
	}

	#[test]
	fn test_redacts_past_brackets_in_path_and_query() {
		let cases = [
			format!("https://api.example.com/v1?filter[a]=1&apikey={}", KEY),
			format!("https://rpc.ankr.com/eth/(x)/{}", KEY),
			format!("https://rpc.example.com/v2/{}'x", KEY),
		];
		for line in cases {
			let redacted = redact_urls(&line);
			assert!(!redacted.contains(KEY), "{}", redacted);
		}
	}

	#[test]
	fn test_redaction_is_idempotent() {
		for text in [
			"url (https://eth-mainnet.g.alchemy.com/v2/KEY).",
			"<https://user:pw@rpc.example.com:8545/x?y=1>",
			"wss://{{template}}/x, then",
			"https://[fe80::1%eth0]:8545/k",
			"plain https://example.com/ and https://example.com",
		] {
			let once = redact_urls(text).into_owned();
			assert_eq!(redact_urls(&once), once, "{}", text);
			assert!(!once.contains("KEY") && !once.contains("pw@"), "{}", once);
		}
	}

	#[test]
	fn test_keeps_trailing_punctuation() {
		assert_eq!(
			redact_urls("connected to https://node.example.com:8545, retrying"),
			"connected to https://node.example.com:8545, retrying"
		);
		assert_eq!(
			redact_urls(&format!("see (https://a.example.com/v2/{}).", KEY)),
			"see (https://a.example.com/<redacted>)."
		);
	}

	#[test]
	fn test_keeps_text_without_secrets() {
		let line = "HTTP error: status 429 for host avax-mainnet.g.alchemy.com via https://api.avax.network/";
		assert_eq!(redact_urls(line), line);
		assert_eq!(redact_urls("no urls here"), "no urls here");
	}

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

	#[test]
	fn test_json_lines_are_redacted() {
		let buffer = Buffer::default();
		let subscriber = tracing_subscriber::registry().with(
			fmt::layer()
				.event_format(RedactingFormatter::new(JsonFormatter))
				.with_writer(buffer.clone()),
		);
		let url = format!("https://avax-mainnet.g.alchemy.com/v2/{}", KEY);
		tracing::subscriber::with_default(subscriber, || {
			tracing::error!(error = %format!("HTTP error: status 429 for URL {}", url), "RPC failed at {}", url);
		});

		let output = String::from_utf8(buffer.0.lock().unwrap().clone()).unwrap();
		assert!(!output.contains(KEY), "{}", output);
		let line: serde_json::Value = serde_json::from_str(output.trim()).unwrap();
		assert_eq!(
			line["message"],
			"RPC failed at https://avax-mainnet.g.alchemy.com/<redacted>"
		);
		assert_eq!(
			line["metadata"]["error"],
			"HTTP error: status 429 for URL https://avax-mainnet.g.alchemy.com/<redacted>"
		);
	}

	#[test]
	fn test_multiline_json_lines_are_redacted() {
		let buffer = Buffer::default();
		let subscriber = tracing_subscriber::registry().with(
			fmt::layer()
				.event_format(RedactingFormatter::new(JsonFormatter))
				.with_writer(buffer.clone()),
		);
		tracing::subscriber::with_default(subscriber, || {
			tracing::error!("RPC failed:\nhttps://avax-mainnet.g.alchemy.com/v2/{}", KEY);
		});

		let output = String::from_utf8(buffer.0.lock().unwrap().clone()).unwrap();
		assert!(!output.contains(KEY), "{}", output);
	}

	#[test]
	fn test_ansi_text_lines_are_redacted() {
		let buffer = Buffer::default();
		let format = fmt::format().with_ansi(true).with_target(true).compact();
		let subscriber = tracing_subscriber::registry().with(
			fmt::layer()
				.event_format(RedactingFormatter::new(format))
				.fmt_fields(fmt::format::PrettyFields::new())
				.with_writer(buffer.clone()),
		);
		let url = format!("https://avax-mainnet.g.alchemy.com/v2/{}", KEY);
		tracing::subscriber::with_default(subscriber, || {
			tracing::error!(rpc_url = %url, "RPC failed at {}", url);
		});

		let output = String::from_utf8(buffer.0.lock().unwrap().clone()).unwrap();
		assert!(!output.contains(KEY), "{:?}", output);
	}
}
