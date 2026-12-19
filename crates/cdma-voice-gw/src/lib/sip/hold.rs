//! SDP direction for SIP hold (RFC 3264 §8.4).

use std::fmt::Write as _;

/// The local SDP of one session and the hold state it reflects.
#[derive(Debug, Clone)]
pub(crate) struct LocalSdp {
    base: String,
    version: u64,
    local_hold: bool,
    remote_hold: bool,
}

impl LocalSdp {
    pub(crate) fn new(base: String) -> Self {
        Self {
            base,
            version: 0,
            local_hold: false,
            remote_hold: false,
        }
    }

    /// Records the local hold state. Returns the new offer, or `None` when it
    /// did not change.
    pub(crate) fn set_local_hold(&mut self, hold: bool) -> Option<String> {
        if self.local_hold == hold {
            return None;
        }
        self.local_hold = hold;
        self.version += 1;
        Some(self.render())
    }

    /// Records a remote offer. Returns the remote hold state when it changed,
    /// and the answer to send.
    pub(crate) fn answer_remote_offer(&mut self, offer: &[u8]) -> (Option<bool>, String) {
        let held = offer_is_hold(offer);
        let changed = held != self.remote_hold;
        if changed {
            self.remote_hold = held;
            self.version += 1;
        }
        (changed.then_some(held), self.render())
    }

    fn direction(&self) -> &'static str {
        match (self.local_hold, self.remote_hold) {
            (false, false) => "sendrecv",
            (true, false) => "sendonly",
            (false, true) => "recvonly",
            (true, true) => "inactive",
        }
    }

    /// The base SDP with its o= session version and direction attribute
    /// replaced. RFC 4566 §5.2 requires a new version for a changed SDP.
    pub(crate) fn render(&self) -> String {
        let mut out = String::with_capacity(self.base.len());
        for line in self.base.split_inclusive("\r\n") {
            let content = line.trim_end_matches("\r\n");
            if let Some(origin) = content.strip_prefix("o=") {
                let mut fields: Vec<&str> = origin.split(' ').collect();
                let version = self.version.to_string();
                if fields.len() >= 3 {
                    fields[2] = &version;
                }
                let _ = write!(out, "o={}\r\n", fields.join(" "));
            } else if is_direction(content) {
                let _ = write!(out, "a={}\r\n", self.direction());
            } else {
                out.push_str(line);
            }
        }
        out
    }
}

fn is_direction(line: &str) -> bool {
    matches!(
        line,
        "a=sendrecv" | "a=sendonly" | "a=recvonly" | "a=inactive"
    )
}

/// True when the peer's offer stops sending toward this side, by a sendonly or
/// inactive direction or an RFC 2543 null connection address.
pub(crate) fn offer_is_hold(sdp: &[u8]) -> bool {
    let sdp = String::from_utf8_lossy(sdp);
    sdp.lines()
        .map(str::trim)
        .any(|line| matches!(line, "a=sendonly" | "a=inactive") || line == "c=IN IP4 0.0.0.0")
}

#[cfg(test)]
mod tests {
    use super::*;

    const BASE: &str = "v=0\r\no=- 0 0 IN IP4 10.0.0.1\r\ns=-\r\nc=IN IP4 10.0.0.1\r\nt=0 0\r\nm=audio 4000 RTP/AVP 0\r\na=rtpmap:0 PCMU/8000\r\na=sendrecv\r\n";

    #[test]
    fn local_hold_offers_sendonly_with_a_new_version() {
        let mut sdp = LocalSdp::new(BASE.to_string());
        let offer = sdp.set_local_hold(true).unwrap();
        assert!(offer.contains("o=- 0 1 IN IP4 10.0.0.1\r\n"));
        assert!(offer.ends_with("a=sendonly\r\n"));
        assert!(sdp.set_local_hold(true).is_none());
        let resume = sdp.set_local_hold(false).unwrap();
        assert!(resume.contains("o=- 0 2 IN IP4"));
        assert!(resume.ends_with("a=sendrecv\r\n"));
    }

    #[test]
    fn remote_hold_is_answered_recvonly() {
        let mut sdp = LocalSdp::new(BASE.to_string());
        let held = BASE.replace("a=sendrecv", "a=sendonly");
        let (change, answer) = sdp.answer_remote_offer(held.as_bytes());
        assert_eq!(change, Some(true));
        assert!(answer.ends_with("a=recvonly\r\n"));
        let (change, _) = sdp.answer_remote_offer(held.as_bytes());
        assert_eq!(change, None);
        sdp.set_local_hold(true);
        assert!(sdp.render().ends_with("a=inactive\r\n"));
        let (change, answer) = sdp.answer_remote_offer(BASE.as_bytes());
        assert_eq!(change, Some(false));
        assert!(answer.ends_with("a=sendonly\r\n"));
        assert!(offer_is_hold(b"v=0\r\nc=IN IP4 0.0.0.0\r\n"));
    }
}
