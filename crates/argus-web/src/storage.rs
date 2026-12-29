//! The Storage panel's data: what `GET /api/storage` returns, and the
//! figures and sentences the panel shows, kept here so they are tested
//! natively (the panel itself is in `web::storage`).

use serde::Deserialize;

const DAY_MS: f64 = 86_400_000.0;

/// `GET /api/storage`.
#[derive(Clone, Debug, Default, PartialEq, Deserialize)]
pub struct Storage {
    pub recordings: Recordings,
    pub event_stills_bytes: u64,
    pub other_bytes: u64,
    pub disk: Option<Disk>,
    pub cloud: Cloud,
    pub now_ms: f64,
}

#[derive(Clone, Debug, Default, PartialEq, Deserialize)]
pub struct Recordings {
    pub bytes: u64,
    pub budget_bytes: Option<u64>,
    pub oldest_ms: Option<f64>,
    pub last_day_bytes: u64,
    pub streams: Vec<Stream>,
}

#[derive(Clone, Debug, Default, PartialEq, Deserialize)]
pub struct Stream {
    pub camera: String,
    pub stream: String,
    pub bytes: u64,
}

#[derive(Clone, Debug, Default, PartialEq, Deserialize)]
pub struct Disk {
    pub total_bytes: u64,
    pub free_bytes: u64,
}

#[derive(Clone, Debug, Default, PartialEq, Deserialize)]
pub struct Cloud {
    pub connected: bool,
    pub uploaded_bytes: u64,
}

/// One camera's recordings: the low resolution stream, and the rest.
#[derive(Clone, Debug, Default, PartialEq)]
pub struct CameraUse {
    pub name: String,
    pub full: u64,
    pub low: u64,
}

impl CameraUse {
    pub fn total(&self) -> u64 {
        self.full + self.low
    }
}

impl Storage {
    /// Everything Argus keeps on this disk.
    pub fn total(&self) -> u64 {
        self.recordings.bytes + self.event_stills_bytes + self.other_bytes
    }

    /// Per camera, the biggest first.
    pub fn cameras(&self) -> Vec<CameraUse> {
        let mut v: Vec<CameraUse> = Vec::new();
        for s in &self.recordings.streams {
            let i = v
                .iter()
                .position(|c| c.name == s.camera)
                .unwrap_or_else(|| {
                    v.push(CameraUse {
                        name: s.camera.clone(),
                        ..Default::default()
                    });
                    v.len() - 1
                });
            if s.stream == "sub" {
                v[i].low += s.bytes;
            } else {
                v[i].full += s.bytes;
            }
        }
        v.sort_by_key(|c| std::cmp::Reverse(c.total()));
        v
    }

    /// Days of footage on this disk.
    pub fn days(&self) -> Option<f64> {
        let oldest = self.recordings.oldest_ms?;
        Some(((self.now_ms - oldest) / DAY_MS).max(0.0))
    }

    /// Full enough that eviction is running. It works in whole chunks, so
    /// usage sits a little either side of the limit.
    pub fn at_limit(&self) -> bool {
        self.recordings
            .budget_bytes
            .is_some_and(|b| self.recordings.bytes as f64 >= b as f64 * 0.995)
    }

    /// What happens to old footage, and how fast it comes in.
    pub fn retention(&self) -> String {
        let mut t = match (self.recordings.budget_bytes, self.at_limit()) {
            (Some(_), true) => {
                "At the limit, so the oldest footage is deleted as new footage comes in."
            }
            (Some(_), false) => "Below the limit, so nothing is being deleted yet.",
            (None, _) => "No limit is set, so footage is kept until the disk is full.",
        }
        .to_string();
        // With less than a day here, a day's worth can't be told.
        if self.days().is_some_and(|d| d >= 1.0) {
            t.push_str(&format!(
                " The cameras recorded {} in the last 24 hours.",
                size(self.recordings.last_day_bytes)
            ));
        }
        t
    }

    /// Set when the disk would fill before the limit is reached.
    pub fn warning(&self) -> Option<String> {
        let free = self.disk.as_ref()?.free_bytes;
        let to_go = self
            .recordings
            .budget_bytes?
            .saturating_sub(self.recordings.bytes);
        (to_go > free).then(|| {
            format!(
                "The disk will fill before the limit is reached: {} to go, {} free. \
                 Lower local_budget_gb or free some space.",
                size(to_go),
                size(free)
            )
        })
    }

    pub fn cloud_line(&self) -> String {
        match (self.cloud.connected, self.cloud.uploaded_bytes) {
            (false, 0) => "Recordings are only on this disk. Footage deleted here is gone.".into(),
            (false, n) => format!(
                "{} was uploaded before, but nothing is being copied now.",
                size(n)
            ),
            (true, n) => format!("Argus has uploaded {} of recordings.", size(n)),
        }
    }
}

/// Bytes as people say them, in decimal units like `local_budget_gb`:
/// "850 GB", "2.1 GB", "2.02 TB", "384 MB".
pub fn size(bytes: u64) -> String {
    let b = bytes as f64;
    if b >= 999.5e9 {
        format!("{:.2} TB", b / 1e12)
    } else if b >= 9.95e9 {
        format!("{:.0} GB", b / 1e9)
    } else if b >= 999.5e6 {
        format!("{:.1} GB", b / 1e9)
    } else if b >= 0.5e6 {
        format!("{:.0} MB", b / 1e6)
    } else if bytes == 0 {
        "0 GB".into()
    } else {
        "under 1 MB".into()
    }
}

/// "3.9 days", "1 day", "7 hours".
pub fn span(days: f64) -> String {
    let (n, unit) = if days >= 0.95 {
        ((days * 10.0).round() / 10.0, "day")
    } else {
        ((days * 24.0).round(), "hour")
    };
    format!("{n} {unit}{}", if n == 1.0 { "" } else { "s" })
}

#[cfg(test)]
mod tests {
    use super::*;

    fn example() -> Storage {
        serde_json::from_str(
            r#"{"recordings":{"bytes":850000000000,"budget_bytes":850000000000,
                 "oldest_ms":0,"last_day_bytes":199800000000,"streams":[
                 {"camera":"back","stream":"main","bytes":130,"oldest_ms":0},
                 {"camera":"back","stream":"sub","bytes":30,"oldest_ms":0},
                 {"camera":"door","stream":"main","bytes":200,"oldest_ms":5}]},
                "event_stills_bytes":2200000000,"other_bytes":800000000,
                "disk":{"total_bytes":2015000000000,"free_bytes":192000000000},
                "cloud":{"connected":false,"uploaded_bytes":0},"now_ms":336960000}"#,
        )
        .unwrap()
    }

    #[test]
    fn reads_what_the_server_sends() {
        let s = example();
        assert_eq!(s.total(), 853_000_000_000);
        let c = s.cameras();
        assert_eq!((c[0].name.as_str(), c[0].full, c[0].low), ("door", 200, 0));
        assert_eq!((c[1].name.as_str(), c[1].full, c[1].low), ("back", 130, 30));
        assert_eq!(span(s.days().unwrap()), "3.9 days");
        assert!(s.at_limit() && s.warning().is_none());
        assert!(s.retention().contains("200 GB in the last 24 hours"));
        assert!(s.cloud_line().contains("only on this disk"));
    }

    #[test]
    fn says_what_is_wrong() {
        let mut s = example();
        s.recordings.bytes = 100_000_000_000;
        assert!(!s.at_limit());
        assert!(s.warning().unwrap().contains("750 GB to go, 192 GB free"));
        s.recordings.budget_bytes = None;
        assert!(s.warning().is_none());
        assert!(s.retention().starts_with("No limit"));
        // Less than a day of footage: no daily figure.
        s.now_ms = 3_600_000.0;
        assert!(!s.retention().contains("24 hours"));
        s.cloud = Cloud {
            connected: true,
            uploaded_bytes: 40_000_000_000,
        };
        assert_eq!(s.cloud_line(), "Argus has uploaded 40 GB of recordings.");
        // Nothing recorded yet.
        s.recordings = Recordings::default();
        assert_eq!(s.days(), None);
    }

    #[test]
    fn sizes_and_spans() {
        for (b, s) in [
            (0, "0 GB"),
            (10, "under 1 MB"),
            (384_000_000, "384 MB"),
            (2_100_000_000, "2.1 GB"),
            (9_960_000_000, "10 GB"),
            (999_600_000_000, "1.00 TB"),
            (2_015_104_376_832, "2.02 TB"),
        ] {
            assert_eq!(size(b), s);
        }
        assert_eq!(span(1.0), "1 day");
        assert_eq!(span(0.3), "7 hours");
    }
}
