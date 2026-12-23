use serde::{Deserialize, Serialize};

#[derive(Serialize, Default)]
pub(crate) struct Progress {
    bytes: u64,
    total: Option<u64>,
    estimated: bool,
    speed: Option<u64>,
    eta: Option<u64>,
    processing: bool,
}

impl Progress {
    pub(super) fn processing(bytes: u64) -> Self {
        Self {
            bytes,
            processing: true,
            ..Default::default()
        }
    }
}

#[derive(Deserialize, Default)]
struct Track {
    format_id: String,
    filesize: Option<u64>,
    filesize_approx: Option<u64>,
    #[serde(skip)]
    bytes: u64,
    #[serde(skip)]
    finished: bool,
}

#[derive(Deserialize)]
struct Sample {
    status: String,
    downloaded_bytes: Option<u64>,
    total_bytes: Option<u64>,
    total_bytes_estimate: Option<f64>,
    speed: Option<f64>,
    eta: Option<f64>,
}

#[derive(Default)]
pub(super) struct Tracker {
    tracks: Vec<Track>,
    pub(super) path: Option<String>,
}

impl Tracker {
    pub(super) fn parse(&mut self, line: &str) -> Result<Option<Progress>, String> {
        if let Some(path) = line.strip_prefix("WT_FILE=") {
            if self.path.is_some() {
                return Err("Lebih dari satu file hasil unduhan.".into());
            }
            self.path =
                Some(serde_json::from_str(path).map_err(|_| "Path hasil unduhan tidak valid.")?);
        } else if let Some(plan) = line.strip_prefix("WT_PLAN=") {
            // Missing format metadata must not prevent a transfer.
            self.tracks = serde_json::from_str(plan).unwrap_or_default();
        } else if let Some(data) = line.strip_prefix("WT_DATA=") {
            return Ok(self.sample(data));
        }
        Ok(None)
    }

    fn sample(&mut self, data: &str) -> Option<Progress> {
        let (json, id) = data.split_once('|')?;
        let id: String = serde_json::from_str(id).ok()?;
        let sample: Sample = serde_json::from_str(json).ok()?;
        if self.tracks.is_empty() {
            self.tracks.push(Track {
                format_id: id.clone(),
                ..Default::default()
            });
        }
        let track = self.tracks.iter_mut().find(|t| t.format_id == id)?;
        track.finished = sample.status == "finished";
        track.bytes = sample
            .downloaded_bytes
            .or(sample.total_bytes.filter(|_| track.finished))?;
        track.filesize = if track.finished {
            Some(track.bytes)
        } else {
            sample.total_bytes.or(track.filesize)
        };
        track.filesize_approx = sample
            .total_bytes_estimate
            .map(|v| v.round() as u64)
            .or(track.filesize_approx);
        let bytes = self
            .tracks
            .iter()
            .try_fold(0u64, |sum, t| sum.checked_add(t.bytes))?;
        if self.tracks.iter().all(|t| t.finished) {
            return Some(Progress::processing(bytes));
        }
        let total = self
            .tracks
            .iter()
            .try_fold(0u64, |sum, t| {
                sum.checked_add(t.filesize.or(t.filesize_approx)?)
            })
            .filter(|n| *n >= bytes && *n > 0);
        let speed = sample
            .speed
            .filter(|v| *v >= 1. && sample.status == "downloading")
            .map(|v| v.round() as u64);
        let eta = match (total, speed) {
            (Some(size), Some(rate)) => Some((size - bytes).div_ceil(rate)),
            _ if self.tracks.len() == 1 => sample.eta.filter(|v| *v >= 0.).map(|v| v.ceil() as u64),
            _ => None,
        };
        Some(Progress {
            bytes,
            total,
            estimated: self.tracks.iter().any(|t| t.filesize.is_none()),
            speed,
            eta,
            processing: false,
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn separate_tracks_share_one_progress_bar() {
        let mut t = Tracker::default();
        t.parse(
            r#"WT_PLAN=[{"format_id":"v","filesize":100},{"format_id":"a","filesize_approx":20}]"#,
        )
        .unwrap();
        let p = t
            .sample(r#"{"status":"downloading","downloaded_bytes":50,"speed":11.9}|"v""#)
            .unwrap();
        assert_eq!(
            (p.bytes, p.total, p.speed, p.eta),
            (50, Some(120), Some(12), Some(6))
        );
        assert!(p.estimated);
        assert!(
            !t.sample(r#"{"status":"finished","downloaded_bytes":100}|"v""#)
                .unwrap()
                .processing
        );
        let p = t
            .sample(
                r#"{"status":"downloading","downloaded_bytes":4,"total_bytes":16,"speed":6}|"a""#,
            )
            .unwrap();
        assert_eq!((p.bytes, p.total, p.eta), (104, Some(116), Some(2)));
        assert!(!p.estimated);
        assert!(
            t.sample(r#"{"status":"finished","downloaded_bytes":16}|"a""#)
                .unwrap()
                .processing
        );
    }
    #[test]
    fn unknown_size_and_duplicate_paths() {
        let mut t = Tracker::default();
        let p = t
            .sample(r#"{"status":"downloading","downloaded_bytes":80}|"360""#)
            .unwrap();
        assert_eq!((p.bytes, p.total, p.speed, p.eta), (80, None, None, None));
        t.parse(r#"WT_FILE="first.mp4""#).unwrap();
        assert!(t.parse(r#"WT_FILE="second.mp4""#).is_err());
    }
}
