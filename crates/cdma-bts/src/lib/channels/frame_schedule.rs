//! Forward traffic frames go out in the 20 ms frame they are stamped for, so
//! every base station in a soft handoff sends the same frame at the same time.

use std::collections::VecDeque;

use parking_lot::Mutex;

/// The Frame Sequence Number counts CDMA System Time in frames modulo 16
/// (A.S0015-A §4.2.14), on Abis as on A3.
pub const FRAME_SEQUENCE_MODULUS: u64 = 16;
const CHIPS_PER_FRAME: u64 = 24_576;
/// A stamp this many frames ahead or fewer is held for its frame. Anything
/// farther ahead reads as late and goes out at once.
const MAX_FRAMES_HELD: u64 = 7;

pub fn frame_sequence_number(frame_start_chip: u64) -> u8 {
    ((frame_start_chip / CHIPS_PER_FRAME) % FRAME_SEQUENCE_MODULUS) as u8
}

/// Frame Sequence Number of a received frame from its chip stamp. A receiver
/// stamps a frame within a power control group of its boundary, so the stamp
/// is rounded to the nearest frame. Every base station in a soft handoff
/// then gives the same mobile frame the same number.
pub fn received_frame_sequence_number(frame_chip: u64) -> u8 {
    frame_sequence_number(frame_chip + CHIPS_PER_FRAME / 2)
}

pub(crate) trait ScheduledFrame {
    /// Frame the controller stamped this for, or `None` to send it in the
    /// next free frame.
    fn fsn(&self) -> Option<u8>;
}

/// Frames from now until the frame `fsn` counts, or `None` when that frame is
/// now or has passed.
fn frames_ahead(frame: &impl ScheduledFrame, air_fsn: u8) -> Option<u64> {
    let fsn = frame.fsn()?;
    let ahead =
        (u64::from(fsn) + FRAME_SEQUENCE_MODULUS - u64::from(air_fsn)) % FRAME_SEQUENCE_MODULUS;
    (1..=MAX_FRAMES_HELD).contains(&ahead).then_some(ahead)
}

fn due(frame: &impl ScheduledFrame, air_fsn: u8) -> bool {
    frames_ahead(frame, air_fsn).is_none()
}

/// Takes the frame to send in the frame starting at `frame_start_chip`:
/// signaling ahead of traffic, and nothing while the next frames are stamped
/// for later.
pub(crate) fn pop_due<T: ScheduledFrame>(
    signaling: &Mutex<VecDeque<T>>,
    traffic: &Mutex<VecDeque<T>>,
    frame_start_chip: u64,
) -> Option<T> {
    let air_fsn = frame_sequence_number(frame_start_chip);
    let signaling_frame = {
        let mut signaling = signaling.lock();
        if signaling.front().is_some_and(|frame| due(frame, air_fsn)) {
            signaling.pop_front()
        } else {
            None
        }
    };
    let mut traffic = traffic.lock();
    if signaling_frame.is_some() {
        // Signaling replaces the traffic frame stamped for the same frame, so
        // the frames behind it keep their places.
        if traffic.front().and_then(ScheduledFrame::fsn) == Some(air_fsn) {
            traffic.pop_front();
        }
        return signaling_frame;
    }
    // The number wraps every 16 frames, so a frame more than 8 frames late
    // reads as stamped ahead. Frames queued behind it then reach past the
    // longest wait, which frames stamped ahead never do.
    let queued = traffic.len() as u64;
    let send = traffic.front().is_some_and(|frame| {
        frames_ahead(frame, air_fsn).is_none_or(|ahead| ahead + queued - 1 > MAX_FRAMES_HELD)
    });
    if send { traffic.pop_front() } else { None }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[derive(Debug, PartialEq)]
    struct Frame(&'static str, Option<u8>);

    impl ScheduledFrame for Frame {
        fn fsn(&self) -> Option<u8> {
            self.1
        }
    }

    fn queue(frames: Vec<Frame>) -> Mutex<VecDeque<Frame>> {
        Mutex::new(frames.into())
    }

    fn chip(air_frame: u64) -> u64 {
        air_frame * CHIPS_PER_FRAME
    }

    #[test]
    fn a_received_frame_stamped_a_power_control_group_early_keeps_its_number() {
        const PCG_CHIPS: u64 = 1_536;
        assert_eq!(received_frame_sequence_number(chip(21)), 5);
        assert_eq!(received_frame_sequence_number(chip(21) - PCG_CHIPS), 5);
        assert_eq!(received_frame_sequence_number(chip(21) + PCG_CHIPS), 5);
    }

    #[test]
    fn a_stamped_frame_waits_for_its_frame() {
        let signaling = queue(vec![]);
        let traffic = queue(vec![Frame("voice", Some(5))]);
        assert_eq!(pop_due(&signaling, &traffic, chip(3)), None);
        assert_eq!(pop_due(&signaling, &traffic, chip(4)), None);
        assert_eq!(
            pop_due(&signaling, &traffic, chip(5)),
            Some(Frame("voice", Some(5)))
        );
    }

    #[test]
    fn the_stamp_wraps_at_sixteen() {
        let signaling = queue(vec![]);
        let traffic = queue(vec![Frame("voice", Some(1))]);
        assert_eq!(pop_due(&signaling, &traffic, chip(31)), None);
        assert_eq!(pop_due(&signaling, &traffic, chip(32)), None);
        assert!(pop_due(&signaling, &traffic, chip(33)).is_some());
    }

    #[test]
    fn a_late_frame_goes_out_at_once() {
        let signaling = queue(vec![]);
        let traffic = queue(vec![Frame("late", Some(2))]);
        assert!(pop_due(&signaling, &traffic, chip(4)).is_some());
    }

    #[test]
    fn a_backlog_is_sent_instead_of_held_for_a_wrapped_number() {
        let signaling = queue(vec![]);
        // Ten frames stamped 0 to 9 arrive together at frame 10. The first
        // reads as six frames ahead.
        let traffic = queue(
            (0..10)
                .map(|fsn| Frame("stalled", Some(fsn)))
                .collect::<Vec<_>>(),
        );
        assert!(pop_due(&signaling, &traffic, chip(10)).is_some());
        assert!(pop_due(&signaling, &traffic, chip(11)).is_some());
    }

    #[test]
    fn frames_stamped_ahead_are_held_while_the_queue_matches_their_lead() {
        let signaling = queue(vec![]);
        let traffic = queue(vec![
            Frame("a", Some(6)),
            Frame("b", Some(7)),
            Frame("c", Some(8)),
            Frame("d", Some(9)),
        ]);
        assert_eq!(pop_due(&signaling, &traffic, chip(3)), None);
        assert_eq!(pop_due(&signaling, &traffic, chip(5)), None);
        assert_eq!(
            pop_due(&signaling, &traffic, chip(6)),
            Some(Frame("a", Some(6)))
        );
    }

    #[test]
    fn an_unstamped_frame_goes_out_in_the_next_frame() {
        let signaling = queue(vec![]);
        let traffic = queue(vec![Frame("legacy", None)]);
        assert!(pop_due(&signaling, &traffic, chip(9)).is_some());
    }

    #[test]
    fn signaling_replaces_the_traffic_frame_of_the_same_frame() {
        let signaling = queue(vec![Frame("order", Some(7))]);
        let traffic = queue(vec![Frame("voice 7", Some(7)), Frame("voice 8", Some(8))]);
        assert_eq!(
            pop_due(&signaling, &traffic, chip(7)),
            Some(Frame("order", Some(7)))
        );
        assert_eq!(
            pop_due(&signaling, &traffic, chip(8)),
            Some(Frame("voice 8", Some(8)))
        );
        assert_eq!(pop_due(&signaling, &traffic, chip(9)), None);
    }

    #[test]
    fn signaling_stamped_for_later_does_not_block_traffic_due_now() {
        let signaling = queue(vec![Frame("order", Some(9))]);
        let traffic = queue(vec![Frame("voice", Some(8))]);
        assert_eq!(
            pop_due(&signaling, &traffic, chip(8)),
            Some(Frame("voice", Some(8)))
        );
    }
}
