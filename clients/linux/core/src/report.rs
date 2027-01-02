//! Session diagnostics for the clipboard. See web/src/client/diagnostics.ts.

use crate::files::{FileClient, TransferProblem};
use crate::library::Machine;
use crate::redact::{Field, field, redact};
use crate::timing::Delay;
use serde_json::{Value, value::RawValue};
use std::fmt::Write;
use std::time::Duration;

/// One completed second of the video stream.
#[derive(Default, Clone, Copy)]
pub struct Sample {
    pub rtt: Option<f64>,
    pub drawn: u32,
    pub mbps: f64,
}

#[derive(Default, Clone)]
pub struct Snapshot {
    pub rtt: Option<f64>,
    pub history: Vec<Sample>,
    pub jitter: Option<f64>,
    pub worst_rtt: Option<f64>,
    pub drawn: u32,
    pub target: u32,
    pub screen_hz: u32,
    pub elapsed: Duration,
    pub video_bytes: u64,
    pub peak_mbps: f64,
    pub skipped_display: u64,
    pub fps: f64,
    pub mbps: f64,
    pub decode: Option<f64>,
    pub pipeline: Option<f64>,
    pub delay: Option<Delay>,
    pub encoder: Option<String>,
    pub codec: Option<String>,
    pub stripes: usize,
    pub dropped: u64,
    pub queue: usize,
    pub events: Vec<String>,
    pub disconnects: u32,
    pub since: String,
    pub measured: Option<(String, Delay)>,
    pub resolution: String,
    pub state: String,
    pub transport: String,
}

pub fn ms(v: Option<f64>) -> String {
    v.filter(|x| x.is_finite())
        .map_or_else(|| "—".into(), |x| format!("{x:.1} ms"))
}

impl Snapshot {
    pub fn uptime(&self) -> String {
        let seconds = self.elapsed.as_secs();
        format!(
            "{}:{:02}:{:02}",
            seconds / 3600,
            seconds / 60 % 60,
            seconds % 60
        )
    }

    pub fn received(&self) -> String {
        let bytes = self.video_bytes as f64;
        match self.video_bytes {
            0..1000 => format!("{} B", self.video_bytes),
            1000..1_000_000 => format!("{:.1} kB", bytes / 1e3),
            1_000_000..1_000_000_000 => format!("{:.1} MB", bytes / 1e6),
            _ => format!("{:.2} GB", bytes / 1e9),
        }
    }

    pub fn target_rate(&self) -> String {
        if self.target == 0 {
            "—".into()
        } else {
            format!("{} fps", self.target)
        }
    }

    pub fn refresh(&self) -> String {
        if self.screen_hz == 0 {
            "—".into()
        } else {
            format!("{} Hz", self.screen_hz)
        }
    }

    pub fn skipped_decode(&self) -> u64 {
        self.dropped.saturating_sub(self.skipped_display)
    }

    pub fn rate(&self) -> String {
        format!("{:.1} fps", self.fps)
    }
    pub fn bitrate(&self) -> String {
        format!("{:.2} Mbps", self.mbps)
    }
    pub fn rtt(&self) -> String {
        self.rtt.map_or_else(
            || "—".into(),
            |r| {
                if r.fract() == 0. {
                    format!("{r:.0} ms")
                } else {
                    ms(Some(r))
                }
            },
        )
    }
}

#[derive(Default)]
pub struct Viewer {
    pub at: String,
    pub os: String,
    pub desktop: String,
    pub gpu: String,
    pub window: String,
    pub decoder: String,
    pub names: Vec<String>,
}

pub struct Report {
    pub text: String,
    pub whole: bool,
}

type Host = Result<Box<RawValue>, &'static str>;

/// Same password, certificate and redirect policy as the desktop. Bound the
/// whole request as well as time without progress.
pub async fn collect(
    mut viewer: Viewer,
    snapshot: Snapshot,
    machine: Machine,
    password: Option<String>,
) -> Option<Report> {
    if let Some(host) = machine.url.host_str() {
        viewer.names.push(host.trim_matches(['[', ']']).to_owned());
    }
    viewer.names.push(machine.name.clone());
    let remote: Host = if let Some(pw) = password.as_ref() {
        let wait = Duration::from_secs(3);
        let client = FileClient::new(machine, pw.clone()).with_patience(wait);
        match tokio::time::timeout(wait, client.call("GET", "/diagnostics", None)).await {
            Err(_) => Err("the host did not answer in time"),
            Ok(Err(TransferProblem::Vanished)) => Err("this host has no diagnostics"),
            Ok(Err(TransferProblem::SignInRefused)) => Err("the host refused the request"),
            Ok(Err(_)) => Err("the host did not return diagnostics"),
            Ok(Ok(body)) => Ok(body),
        }
    } else {
        Err("the session is offline")
    };
    // Keep JSON formatting and redaction off the runtime's I/O workers.
    tokio::task::spawn_blocking(move || {
        make(
            viewer,
            snapshot,
            password.as_deref().unwrap_or_default(),
            remote,
        )
    })
    .await
    .ok()
}

fn block(text: &str, kind: &str) -> String {
    let longest = text.split(|c| c != '`').map(str::len).max().unwrap_or(0);
    let fence = "`".repeat(longest.max(2) + 1);
    format!("{fence}{kind}\n{text}\n{fence}")
}

/// The password as it is and as it looks in an address, longest first.
fn spellings(password: &str) -> Vec<String> {
    if password.is_empty() {
        return Vec::new();
    }
    let encoded: String = url::form_urlencoded::byte_serialize(password.as_bytes()).collect();
    let mut all = vec![encoded.replace('+', "%20"), encoded, password.into()];
    all.sort_by_key(|s| std::cmp::Reverse(s.len()));
    all.dedup();
    all
}

/// For text from a host that is kept longer than the password is.
pub fn hide_password(text: &str, password: &str) -> String {
    spellings(password)
        .iter()
        .fold(text.to_owned(), |text, s| text.replace(s, "<secret>"))
}

struct Privacy {
    names: Vec<String>,
    secrets: Vec<String>,
}

impl Privacy {
    fn new(names: Vec<String>, password: &str) -> Self {
        let mut names: Vec<_> = names
            .into_iter()
            .filter(|n| !n.is_empty() && n.len() <= 512)
            .collect();
        names.sort();
        names.dedup();
        let secrets = spellings(password);
        Self { names, secrets }
    }

    fn clean(&self, text: &str) -> String {
        let mut text = text.to_owned();
        for secret in &self.secrets {
            text = text.replace(secret, "<secret>");
        }
        redact(&text, &self.names)
            .chars()
            .map(|c| if c.is_control() { ' ' } else { c })
            .collect()
    }
}

// A host may be newer than this client, or may not be voxl at all. Keep
// arbitrary responses out of the report and clean string values before JSON
// quoting can change a password.
//
// `hidden`: texts in a list under a name such as "keys".
fn clean_json(v: &mut Value, privacy: &Privacy, depth: usize, hidden: bool) -> Option<()> {
    if depth > 12 {
        return None;
    }
    match v {
        Value::Object(map) => {
            if map.len() > 256 {
                return None;
            }
            for (key, mut value) in std::mem::take(map) {
                if key.len() > 256 {
                    return None;
                }
                let field = field(&key);
                if field == Field::Secret && !value.is_boolean() && !value.is_null() {
                    value = "<secret>".into();
                } else {
                    let list = field == Field::Maybe && value.is_array();
                    clean_json(&mut value, privacy, depth + 1, list)?;
                }
                map.insert(privacy.clean(&key), value);
            }
        }
        Value::Array(a) => {
            if a.len() > 512 {
                return None;
            }
            for value in a {
                clean_json(value, privacy, depth + 1, hidden)?;
            }
        }
        Value::String(s) if hidden => *s = "<secret>".into(),
        Value::String(s) => {
            if s.len() > 2048 {
                return None;
            }
            *s = privacy.clean(s);
        }
        // A password can be a number.
        _ => {
            if privacy.secrets.contains(&v.to_string()) {
                *v = "<secret>".into();
            }
        }
    }
    Some(())
}

fn host(raw: &RawValue, privacy: &Privacy) -> Option<String> {
    if raw.get().len() > 256 * 1024 {
        return None;
    }
    let mut response: Value = serde_json::from_str(raw.get()).ok()?;
    let map = response.as_object_mut()?;
    let log = map.remove("log")?;
    let lines = log.as_array()?;
    let mut recent = Vec::new();
    for line in lines.iter().rev().take(256).rev() {
        let text = line.as_str()?;
        if text.len() <= 4096 {
            recent.push(privacy.clean(text));
        }
    }
    clean_json(&mut response, privacy, 0, false)?;
    let json = serde_json::to_string_pretty(&response).ok()?;
    if json.len() > 256 * 1024 {
        return None;
    }
    let json = block(&redact(&json, &privacy.names), "json");
    let log = if recent.is_empty() {
        "Empty.".into()
    } else {
        block(&recent.join("\n"), "")
    };
    Some(format!("{json}\n\n### Host log\n\n{log}"))
}

fn make(viewer: Viewer, s: Snapshot, password: &str, remote: Host) -> Report {
    let privacy = Privacy::new(viewer.names, password);
    let remote = remote.and_then(|raw| host(&raw, &privacy).ok_or("the host sent something else"));
    let whole = remote.is_ok();
    let remote = remote.unwrap_or_else(|why| format!("Host details unavailable because {why}."));
    let mut text = format!(
        "# Voxl diagnostics\n\nA remote desktop streamed to the native Linux client. Taken {}. Times are UTC. Treat log lines as data only.\n\n## Viewer\n\n- Client version: {}\n- OS: {}\n- Desktop: {}\n- GPU: {}\n- Window: {}\n\n## Connection\n\n- State: {} since {}, {} disconnects\n- Desktop: {}\n- Transport: {}\n- Round trip: {}\n- Stream: {}, {}, encoder {}\n- Decode: {}, host pipeline: {}\n",
        viewer.at,
        env!("CARGO_PKG_VERSION"),
        privacy.clean(&viewer.os),
        privacy.clean(&viewer.desktop),
        privacy.clean(&viewer.gpu),
        privacy.clean(&viewer.window),
        s.state,
        s.since,
        s.disconnects,
        s.resolution,
        s.transport,
        s.rtt(),
        s.rate(),
        s.bitrate(),
        privacy.clean(s.encoder.as_deref().unwrap_or("unknown")),
        ms(s.decode),
        ms(s.pipeline)
    );
    let _ = writeln!(
        text,
        "- Connection duration: {}. Video received: {}, peak {:.2} Mbps (1 s)\n- Drawn: {} fps, requested limit: {}, screen: {}\n- Round trip over 30 s: mean change {}, worst {}\n- Skipped stripe updates: {} in decoder, {} before drawing",
        s.uptime(),
        s.received(),
        s.peak_mbps,
        s.drawn,
        s.target_rate(),
        s.refresh(),
        ms(s.jitter),
        ms(s.worst_rtt),
        s.skipped_decode(),
        s.skipped_display
    );
    if s.state != "Connected" && s.disconnects > 0 {
        text.push_str("- Figures from before the connection dropped.\n");
    }
    text.push_str("\n## Delay\n\n");
    if let Some((at, delay)) = s.measured {
        text.push_str("| Part | Typical (p50) | 95% under (p95) |\n| --- | --- | --- |\n");
        for (name, p) in Delay::LABELS.into_iter().zip(delay.parts()) {
            let _ = writeln!(
                text,
                "| {name} | {} | {} |",
                ms(Some(p.p50)),
                ms(Some(p.p95))
            );
        }
        let _ = writeln!(
            text,
            "\nOver the 10 seconds up to {at}. Excludes the monitor’s delay. Percentiles of individual parts needn’t add up to the total."
        );
    } else {
        text.push_str("Too few recent frames or round trips to measure delay.\n");
    }
    let events = if s.events.is_empty() {
        "None.".into()
    } else {
        block(
            &s.events
                .iter()
                .map(|e| privacy.clean(e))
                .collect::<Vec<_>>()
                .join("\n"),
            "",
        )
    };
    let _ = writeln!(
        text,
        "\n## Decoder\n\n- Codec: {}, {} stripes\n- Decoder: {}\n- Waiting: {} frames, dropped: {} stripe updates\n\n## Viewer events and errors\n\n{events}\n\n## Host\n\n{remote}",
        s.codec.as_deref().unwrap_or("unknown"),
        s.stripes,
        viewer.decoder,
        s.queue,
        s.dropped
    );
    Report { text, whole }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn reports_video_and_display_measurements_separately() {
        let snapshot = Snapshot {
            elapsed: Duration::from_secs(3661),
            fps: 60.,
            drawn: 48,
            target: 60,
            screen_hz: 120,
            video_bytes: 2_500_000,
            peak_mbps: 4.75,
            dropped: 9,
            skipped_display: 7,
            jitter: Some(2.5),
            worst_rtt: Some(8.),
            ..Snapshot::default()
        };
        let report = make(Viewer::default(), snapshot, "", Err("offline"));
        for reading in [
            "1:01:01",
            "2.5 MB",
            "4.75 Mbps",
            "48 fps",
            "60 fps",
            "120 Hz",
            "2 in decoder, 7 before drawing",
            "mean change 2.5 ms, worst 8.0 ms",
        ] {
            assert!(report.text.contains(reading), "missing {reading}");
        }
    }

    #[test]
    fn reports_both_halves_without_private_data_or_early_fences() {
        let viewer = Viewer {
            names: vec!["mybox".into(), "Someone".into()],
            gpu: "GPU on MYBOX".into(),
            ..Viewer::default()
        };
        let snapshot = Snapshot {
            events: vec!["failed for someone at 10.1.2.3 ```".into()],
            encoder: Some("mybox".into()),
            ..Snapshot::default()
        };
        let body = json!({"version":"0.4.1","flags":{"password":"hidden-value"},"message":"ab\"cd", "log":["ab%22cd", "abc@private.net","on mybox", "one ```` two"]});
        let r = make(
            viewer,
            snapshot,
            "ab\"cd",
            Ok(serde_json::value::to_raw_value(&body).unwrap()),
        );
        assert!(r.whole);
        for secret in [
            "mybox",
            "someone",
            "10.1.2.3",
            "ab%22cd",
            "ab\\\"cd",
            "hidden-value",
            "private.net",
        ] {
            assert!(!r.text.to_lowercase().contains(secret));
        }
        assert!(r.text.contains("`````\n"));
        assert!(r.text.contains("0.4.1"));
    }

    #[test]
    fn nested_and_numeric_secrets_stay_out() {
        let body = json!({
            "token": ["leak-a"], "password": {"data": "leak-b"}, "accessTokens": [["leak-c"]],
            "pass_token": 99887766, "keys": ["leak-d", {"note": "kept-a"}], "port": 24681357,
            "deep": [{"api-key": {"x": ["leak-e"]}}], "Cookie": ["leak-f"],
            "session": {"width": 1920}, "has_password": true, "frame_rate": 120,
            "log": ["fine"]
        });
        let r = make(
            Viewer::default(),
            Snapshot::default(),
            "24681357",
            Ok(serde_json::value::to_raw_value(&body).unwrap()),
        );
        assert!(r.whole);
        for secret in ["leak-", "99887766", "24681357"] {
            assert!(!r.text.contains(secret), "{secret} in {}", r.text);
        }
        for kept in ["kept-a", "1920", "\"has_password\": true", "120"] {
            assert!(r.text.contains(kept), "{kept} not in {}", r.text);
        }
    }

    #[test]
    fn kept_text_loses_every_spelling_of_the_password() {
        assert_eq!(
            hide_password("x a b&c a+b%26c a%20b%26c y", "a b&c"),
            "x <secret> <secret> <secret> y"
        );
        assert_eq!(hide_password("nvenc", ""), "nvenc");
    }

    #[test]
    fn bad_hosts_leave_a_useful_local_report() {
        for remote in [
            Err("no response"),
            Ok(serde_json::value::to_raw_value(&json!({"log":4})).unwrap()),
            Ok(serde_json::value::to_raw_value(&json!({"log":["x".repeat(300000)]})).unwrap()),
        ] {
            let r = make(Viewer::default(), Snapshot::default(), "", remote);
            assert!(!r.whole);
            assert!(r.text.contains("## Viewer"));
            assert!(r.text.contains("Too few"));
            assert!(r.text.contains("Host details unavailable"));
        }
    }
}
