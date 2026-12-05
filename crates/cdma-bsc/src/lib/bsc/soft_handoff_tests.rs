use std::sync::Arc;
use std::time::{Duration, Instant};

use cdma_abis::bearer::{
    ChannelFamily, FrameContent, ReverseFchDcchFrame, TrafficFrame as AbisTrafficFrame,
};
use cdma_common::access::{AccessMessage, PilotReport, PilotStrengthMeasurementMessage};
use cdma_common::lac::handoff_messages::HandoffDirectionMessage;
use cdma_common::lac::message_types::MessageId;
use parking_lot::Mutex;

use super::soft_handoff::LegState;
use super::tests::test_bsc_with_active_traffic_channel;
use super::*;
use crate::abis_edge::{
    BearerFrame, BearerStats, BtsBearerClient, BtsControlClient, BtsReleaseRequestEvent,
    BtsTrafficChannelHandle, ForwardBearerQueue, HandoffLegRequest,
};

const SERVICE_OPTION_EVRC: u16 = 3;
const TARGET_PILOT_PN: u16 = 12;
const TARGET_WALSH: u8 = 33;
const TARGET_CELL: AccessCellId = AccessCellId {
    cell: 77,
    sector: 1,
};

fn access_delay(
    cell: AccessCellId,
    one_way_delay_100ns: u16,
) -> super::mobiles::AccessDelayReading {
    super::mobiles::AccessDelayReading {
        cell,
        one_way_delay_100ns,
        message: "Registration Message".to_string(),
        measured_at_ms: 0,
    }
}

#[derive(Default)]
struct MockBearer {
    sent: Mutex<Vec<BearerFrame>>,
    received: Mutex<Vec<BearerFrame>>,
}

impl BtsBearerClient for MockBearer {
    fn send_frame(&self, frame: BearerFrame) -> Result<(), String> {
        self.sent.lock().push(frame);
        Ok(())
    }

    fn receive_frame(&self, _frame: BearerFrame) -> Result<Option<BearerFrame>, String> {
        Ok(None)
    }

    fn receive_datagram(
        &self,
        _datagram: cdma_abis::udp_bearer::UdpBearerDatagram,
    ) -> Result<Option<BearerFrame>, String> {
        Ok(None)
    }

    fn drain_received_frames(&self) -> Vec<BearerFrame> {
        std::mem::take(&mut self.received.lock())
    }

    fn stats(&self) -> BearerStats {
        BearerStats::default()
    }
}

#[derive(Default)]
struct MockCell {
    bearer: MockBearer,
    leg_requests: Mutex<Vec<HandoffLegRequest>>,
    deallocated: Mutex<Vec<u8>>,
    release_requests: Mutex<Vec<BtsReleaseRequestEvent>>,
    refuse_legs: Mutex<bool>,
}

impl MockCell {
    fn receive(&self, walsh_code: u8, fsn: u8, fqi: bool) {
        self.bearer.received.lock().push(BearerFrame {
            channel_family: ChannelFamily::Fch,
            bearer_id: u32::from(walsh_code),
            tx_frame_number: 0,
            traffic_frame: AbisTrafficFrame::ReverseFchDcch(ReverseFchDcchFrame {
                channel_family: ChannelFamily::Fch,
                soft_handoff_leg: 0,
                fsn,
                fqi,
                reverse_link_quality: 0,
                scaling: 0,
                packet_arrival_time_error: 0,
                frame_content: FrameContent::FchRc1_1200,
                fpc_s: 0,
                eib: false,
                reverse_link_information: vec![0; 2],
                message_crc: 0,
            }),
            queue: ForwardBearerQueue::Traffic,
        });
    }

    fn sent_fsns(&self, walsh_code: u8) -> Vec<u8> {
        self.bearer
            .sent
            .lock()
            .iter()
            .filter(|frame| frame.bearer_id == u32::from(walsh_code))
            .filter_map(|frame| match &frame.traffic_frame {
                AbisTrafficFrame::ForwardFchDcch(fch) => Some(fch.fsn),
                _ => None,
            })
            .collect()
    }

    fn sent_count(&self) -> usize {
        self.bearer.sent.lock().len()
    }
}

#[async_trait::async_trait]
impl BtsControlClient for MockCell {
    fn bearer_client(&self) -> Option<&dyn BtsBearerClient> {
        Some(&self.bearer)
    }

    async fn allocate_rc1_traffic(
        &self,
        _lc_generator: cdma_common::phy::long_code::LongCodeGenerator,
        _initial_lc_chip: u64,
        _esn: u32,
        _service_option: Option<u16>,
    ) -> Option<BtsTrafficChannelHandle> {
        None
    }

    async fn allocate_rc2_traffic(
        &self,
        _lc_generator: cdma_common::phy::long_code::LongCodeGenerator,
        _initial_lc_chip: u64,
        _esn: u32,
        _service_option: Option<u16>,
    ) -> Option<BtsTrafficChannelHandle> {
        None
    }

    async fn allocate_rc3_traffic(
        &self,
        _lc_generator: cdma_common::phy::long_code::LongCodeGenerator,
        _initial_lc_chip: u64,
        _fpc_subchan_gain: u8,
        _esn: u32,
        _include_sch: bool,
        _service_option: Option<u16>,
    ) -> Option<BtsTrafficChannelHandle> {
        None
    }

    async fn allocate_handoff_leg(
        &self,
        request: HandoffLegRequest,
    ) -> Option<BtsTrafficChannelHandle> {
        if *self.refuse_legs.lock() {
            return None;
        }
        let handle = BtsTrafficChannelHandle {
            walsh_code: TARGET_WALSH,
            bearer_id: u32::from(TARGET_WALSH),
            for_rc: request.for_rc,
            rev_rc: request.rev_rc,
            rc_label: "RC",
            power_control_delay_pcgs: 8,
            sch_walsh_code: None,
        };
        self.leg_requests.lock().push(request);
        Some(handle)
    }

    async fn deallocate_traffic(&self, walsh_code: u8) {
        self.deallocated.lock().push(walsh_code);
    }

    async fn set_traffic_gain(&self, _walsh_code: u8, _gain_linear: f32) -> bool {
        false
    }

    async fn install_rx_request(&self, _request: cdma_common::traffic::TrafficRxRequest) {}

    async fn drop_pending_rx_request(&self, _walsh_code: u8) {}

    async fn request_rx_removal(&self, _walsh_code: u8) {}

    fn send_pch_message(
        &self,
        _message: cdma_abis::control::typed::PchMessageTransferMessage,
    ) -> Result<(), String> {
        Ok(())
    }

    fn drain_bts_release_requests(&self) -> Vec<BtsReleaseRequestEvent> {
        std::mem::take(&mut self.release_requests.lock())
    }

    fn traffic_queue_len(&self, _walsh_code: u8) -> Option<usize> {
        None
    }

    fn last_traffic_enqueue_at(&self, _walsh_code: u8) -> Option<Instant> {
        None
    }
}

struct TwoCells {
    bsc: Bsc,
    traffic_rx: tokio::sync::broadcast::Receiver<TrafficEvent>,
    serving: Arc<MockCell>,
    target: Arc<MockCell>,
    cell: AccessCellId,
    walsh_code: u8,
}

impl TwoCells {
    /// A connected voice call on the serving cell, with a second cell on the
    /// same carrier at `TARGET_PILOT_PN`.
    async fn new() -> Self {
        let (mut bsc, traffic_rx, walsh_code) =
            test_bsc_with_active_traffic_channel(SERVICE_OPTION_EVRC).await;
        let cell = bsc.mobiles[0].serving_cell.expect("serving cell");
        let serving = Arc::new(MockCell::default());
        bsc.config
            .bts
            .get(cell)
            .expect("serving cell is enrolled")
            .set_control(serving.clone());
        let mut target_params = (*bsc.params_for_cell(cell)).clone();
        target_params.cell = TARGET_CELL;
        target_params.pilot_offset = usize::from(TARGET_PILOT_PN);
        let target = Arc::new(MockCell::default());
        bsc.config
            .bts
            .enroll(target_params, None, None)
            .expect("second cell enrolls")
            .set_control(target.clone());
        bsc.mobiles[0]
            .traffic_channel
            .as_mut()
            .expect("traffic channel")
            .mark_voice_connected(true);
        Self {
            bsc,
            traffic_rx,
            serving,
            target,
            cell,
            walsh_code,
        }
    }

    fn serving_pn(&self) -> u16 {
        self.bsc.params_for_cell(self.cell).pilot_offset as u16
    }

    /// A pilot report with the serving pilot as reference and the target
    /// pilot `offset_chips` after its nominal position.
    fn report(
        &self,
        target_keep: bool,
        serving_keep: bool,
        offset_chips: u16,
    ) -> PilotStrengthMeasurementMessage {
        PilotStrengthMeasurementMessage {
            ref_pn: self.serving_pn(),
            pilot_strength: 14,
            keep: serving_keep,
            pilots: vec![PilotReport {
                pilot_pn_phase: TARGET_PILOT_PN * 64 + offset_chips,
                pilot_strength: 20,
                keep: target_keep,
            }],
        }
    }

    async fn report_pilots(&mut self, report: PilotStrengthMeasurementMessage) {
        self.bsc
            .handle_pilot_strength_measurement(self.cell, self.walsh_code, &report)
            .await;
    }

    fn handoff(&self) -> &super::soft_handoff::HandoffState {
        &self.bsc.mobiles[0]
            .traffic_channel
            .as_ref()
            .expect("traffic channel")
            .handoff
    }

    fn pending_direction(&self) -> HandoffDirectionMessage {
        self.handoff()
            .pending
            .as_ref()
            .expect("a direction is outstanding")
            .message
            .clone()
    }

    async fn complete(&mut self) {
        let message = self.pending_direction();
        let pilots: Vec<u16> = message.pilots.iter().map(|pilot| pilot.pilot_pn).collect();
        let primary = self.bsc.mobiles[0].serving_cell.expect("serving cell");
        let walsh = self.bsc.mobiles[0].current_traffic_walsh().expect("walsh");
        self.bsc
            .handle_handoff_completion(primary, walsh, message.hdm_seq, &pilots)
            .await;
    }

    /// Adds the target cell and completes the handoff.
    async fn enter_soft_handoff(&mut self) {
        self.report_pilots(self.report(true, true, 0)).await;
        self.complete().await;
        assert_eq!(self.handoff().legs.len(), 1);
        assert_eq!(self.handoff().legs[0].state, LegState::Active);
    }

    /// The outstanding direction, or the last one sent when none is
    /// outstanding.
    fn pending_direction_or_last_sent(&mut self) -> HandoffDirectionMessage {
        if let Some(pending) = self.handoff().pending.as_ref() {
            return pending.message.clone();
        }
        let mut last = None;
        while let Ok(event) = self.traffic_rx.try_recv() {
            if let Some(message) = event.handoff_direction {
                last = Some(message);
            }
        }
        last.expect("a direction was sent")
    }

    fn sent_message_ids(&mut self) -> Vec<MessageId> {
        let mut ids = Vec::new();
        while let Ok(event) = self.traffic_rx.try_recv() {
            ids.push(event.mcsb.message_id);
        }
        ids
    }
}

#[tokio::test]
async fn a_reported_neighbor_pilot_adds_its_cell_and_directs_the_mobile() {
    let mut cells = TwoCells::new().await;
    cells.report_pilots(cells.report(true, true, 10)).await;

    let requests = cells.target.leg_requests.lock().clone();
    assert_eq!(requests.len(), 1);
    assert_eq!(requests[0].esn, 0x1234_5678);
    assert_eq!(requests[0].service_option, Some(SERVICE_OPTION_EVRC));
    assert_eq!(requests[0].serving_delay_100ns, 0);
    assert_eq!(requests[0].target_delay_100ns, 81);

    let legs = &cells.handoff().legs;
    assert_eq!(legs.len(), 1);
    assert_eq!(legs[0].cell, TARGET_CELL);
    assert_eq!(legs[0].walsh_code, TARGET_WALSH);
    assert_eq!(legs[0].state, LegState::Adding);

    let message = cells.pending_direction();
    let pilots: Vec<(u16, u16)> = message
        .pilots
        .iter()
        .map(|pilot| (pilot.pilot_pn, pilot.code_chan))
        .collect();
    assert_eq!(
        pilots,
        [
            (cells.serving_pn(), u16::from(cells.walsh_code)),
            (TARGET_PILOT_PN, u16::from(TARGET_WALSH))
        ]
    );
    assert!(message.pilots.iter().all(|pilot| !pilot.pwr_comb_ind));
    // The direction goes out on the old and the new cell.
    assert!(!cells.serving.sent_fsns(cells.walsh_code).is_empty());
    assert_eq!(
        cells.serving.sent_fsns(cells.walsh_code),
        cells.target.sent_fsns(TARGET_WALSH)
    );
}

#[tokio::test]
async fn a_new_leg_starts_from_the_serving_delay_the_bts_measured() {
    let mut cells = TwoCells::new().await;
    cells.bsc.mobiles[0].access_delay = Some(access_delay(cells.cell, 100));
    cells.report_pilots(cells.report(true, true, 10)).await;
    let requests = cells.target.leg_requests.lock().clone();
    assert_eq!(requests[0].serving_delay_100ns, 100);
    assert_eq!(requests[0].target_delay_100ns, 181);

    // Once the call moves, the target cell's delay is the serving delay.
    cells.complete().await;
    cells.report_pilots(cells.report(true, false, 10)).await;
    cells.complete().await;
    assert_eq!(cells.handoff().primary_delay_100ns, Some(181));
}

#[tokio::test]
async fn an_access_delay_from_another_cell_is_not_used() {
    let mut cells = TwoCells::new().await;
    cells.bsc.mobiles[0].access_delay = Some(access_delay(TARGET_CELL, 100));
    cells.report_pilots(cells.report(true, true, 10)).await;
    let requests = cells.target.leg_requests.lock().clone();
    assert_eq!(requests[0].serving_delay_100ns, 0);
    assert_eq!(requests[0].target_delay_100ns, 81);
}

#[tokio::test]
async fn a_report_sent_during_call_setup_adds_the_cell_once_the_call_is_up() {
    let mut cells = TwoCells::new().await;
    cells.bsc.mobiles[0]
        .traffic_channel
        .as_mut()
        .expect("traffic channel")
        .channel_state = super::ChannelState::WaitingMsAck {
        bs_ack_sent_at: Instant::now(),
    };
    cells.report_pilots(cells.report(true, true, 0)).await;
    assert!(cells.handoff().legs.is_empty());

    cells.bsc.mobiles[0]
        .traffic_channel
        .as_mut()
        .expect("traffic channel")
        .channel_state = super::ChannelState::Active;
    cells.bsc.poll_soft_handoff().await;
    assert_eq!(cells.handoff().legs.len(), 1);
    assert_eq!(cells.handoff().legs[0].cell, TARGET_CELL);
}

#[tokio::test]
async fn an_access_message_on_another_cell_releases_the_channel_left_behind() {
    let mut cells = TwoCells::new().await;
    let ms = &cells.bsc.mobiles[0];
    let mut event = super::tests::test_access_event();
    event.message_id = MessageId::Registration;
    event.msg_type_name = "Registration Message".to_string();
    event.cell = Some(TARGET_CELL);
    event.esn = ms.esn;
    event.imsi_class = Some(0);
    let (imsi_m_s1, imsi_m_s2) = ms.imsi_s_components().expect("IMSI_S");
    event.imsi_m_s1 = Some(imsi_m_s1);
    event.imsi_m_s2 = Some(imsi_m_s2);
    event.imsi_mcc = Some(310);
    event.imsi_11_12 = Some(99);
    assert_eq!(
        cells.bsc.extract_fwd_address(&event).as_ref(),
        Some(&cells.bsc.mobiles[0].fwd_address)
    );

    cells.bsc.handle_access_event(event).await;

    assert_eq!(*cells.serving.deallocated.lock(), [cells.walsh_code]);
    assert!(cells.target.deallocated.lock().is_empty());
}

#[tokio::test]
async fn handoff_completion_confirms_the_leg_and_updates_the_neighbor_list() {
    let mut cells = TwoCells::new().await;
    cells.enter_soft_handoff().await;
    assert!(cells.handoff().pending.is_none());
    let ids = cells.sent_message_ids();
    assert!(
        ids.contains(&MessageId::UniversalHandoffDirection)
            || ids.contains(&MessageId::ExtendedHandoffDirection),
        "{ids:?}"
    );
    let info = &cells.bsc.mobiles.snapshot(&cells.bsc.config.bts)[0];
    assert_eq!(info.soft_handoff_legs.len(), 2);
    assert!(info.soft_handoff_legs[0].primary);
    assert_eq!(info.soft_handoff_legs[1].pilot_pn, TARGET_PILOT_PN);
    assert_eq!(info.soft_handoff_legs[1].state, LegState::Active);
}

#[tokio::test]
async fn forward_voice_goes_to_every_cell_with_one_frame_number() {
    let mut cells = TwoCells::new().await;
    cells.enter_soft_handoff().await;
    let before = (cells.serving.sent_count(), cells.target.sent_count());
    for _ in 0..3 {
        cells
            .bsc
            .send_forward_fch_traffic_bits(
                cells.cell,
                cells.walsh_code,
                vec![0; 22],
                cdma_bts::channels::ftch::TrafficRate::Full,
            )
            .expect("voice frame is sent");
    }
    assert_eq!(cells.serving.sent_count(), before.0 + 3);
    assert_eq!(cells.target.sent_count(), before.1 + 3);
    let serving = cells.serving.sent_fsns(cells.walsh_code);
    let target = cells.target.sent_fsns(TARGET_WALSH);
    assert_eq!(serving[serving.len() - 3..], target[target.len() - 3..]);
}

#[tokio::test]
async fn one_reverse_frame_per_frame_number_reaches_the_call() {
    let mut cells = TwoCells::new().await;
    cells.enter_soft_handoff().await;

    // Both cells decode frames 1 to 4. The serving cell fails frame 5 and
    // the target decodes it.
    for fsn in 1..=4 {
        cells.serving.receive(cells.walsh_code, fsn, true);
        cells.target.receive(TARGET_WALSH, fsn, true);
        cells.bsc.poll_reverse_bearer_preambles().await;
    }
    cells.serving.receive(cells.walsh_code, 5, false);
    cells.target.receive(TARGET_WALSH, 5, true);
    cells.bsc.poll_reverse_bearer_preambles().await;

    let handoff = cells.handoff();
    assert_eq!(handoff.primary_good_frames, 4);
    assert_eq!(handoff.primary_bad_frames, 1);
    assert_eq!(handoff.legs[0].good_frames, 5);
    assert_eq!(handoff.legs[0].bad_frames, 0);
    assert_eq!(
        handoff.selector.handed_on, 5,
        "one frame per frame number reaches the call"
    );
}

#[tokio::test]
async fn a_frame_from_an_unknown_channel_is_not_selected() {
    let mut cells = TwoCells::new().await;
    cells.enter_soft_handoff().await;
    assert!(
        cells
            .bsc
            .mobiles
            .primary_leg(TARGET_CELL, TARGET_WALSH + 1)
            .is_none()
    );
    assert_eq!(
        cells.bsc.mobiles.primary_leg(TARGET_CELL, TARGET_WALSH),
        Some(super::soft_handoff::RadioLeg {
            cell: cells.cell,
            walsh_code: cells.walsh_code
        })
    );
}

#[tokio::test]
async fn dropping_the_original_cell_moves_the_call_to_the_added_one() {
    let mut cells = TwoCells::new().await;
    cells.enter_soft_handoff().await;

    cells.report_pilots(cells.report(true, false, 0)).await;
    let message = cells.pending_direction();
    assert_eq!(message.pilots.len(), 1);
    assert_eq!(message.pilots[0].pilot_pn, TARGET_PILOT_PN);
    cells.complete().await;

    assert_eq!(cells.bsc.mobiles[0].serving_cell, Some(TARGET_CELL));
    assert_eq!(
        cells.bsc.mobiles[0].current_traffic_walsh(),
        Some(TARGET_WALSH)
    );
    assert!(cells.handoff().legs.is_empty());
    assert_eq!(*cells.serving.deallocated.lock(), [cells.walsh_code]);
    assert!(cells.target.deallocated.lock().is_empty());

    // Voice now goes to the remaining cell only.
    let before = cells.serving.sent_count();
    cells
        .bsc
        .send_forward_fch_traffic_bits(
            TARGET_CELL,
            TARGET_WALSH,
            vec![0; 22],
            cdma_bts::channels::ftch::TrafficRate::Full,
        )
        .expect("voice frame is sent");
    assert_eq!(cells.serving.sent_count(), before);
}

#[tokio::test]
async fn the_history_records_the_call_moving_and_outlives_the_call() {
    use super::soft_handoff::HandoffHistoryEvent as Event;
    let mut cells = TwoCells::new().await;
    cells.enter_soft_handoff().await;
    cells.report_pilots(cells.report(true, false, 0)).await;
    cells.complete().await;

    let serving_pn = cells.serving_pn();
    let events: Vec<Event> = cells
        .handoff()
        .history
        .iter()
        .map(|entry| entry.event.clone())
        .collect();
    assert_eq!(
        events,
        [
            Event::LegAdded {
                cell: TARGET_CELL,
                pilot_pn: TARGET_PILOT_PN,
                walsh_code: TARGET_WALSH,
            },
            Event::ActiveSetConfirmed {
                pilot_pns: vec![serving_pn, TARGET_PILOT_PN],
            },
            Event::ActiveSetConfirmed {
                pilot_pns: vec![TARGET_PILOT_PN],
            },
            Event::CallMoved {
                from_cell: cells.cell,
                from_walsh_code: cells.walsh_code,
                to_cell: TARGET_CELL,
                to_pilot_pn: TARGET_PILOT_PN,
                to_walsh_code: TARGET_WALSH,
            },
        ]
    );

    cells
        .bsc
        .teardown_traffic_channel(TARGET_CELL, TARGET_WALSH)
        .await;
    let kept: Vec<Event> = cells.bsc.mobiles[0]
        .last_handoff_history
        .iter()
        .map(|entry| entry.event.clone())
        .collect();
    assert_eq!(kept, events);
}

#[tokio::test]
async fn the_history_says_why_a_leg_was_removed() {
    use super::soft_handoff::{HandoffHistoryEvent as Event, LegRemovalReason};
    let mut cells = TwoCells::new().await;
    cells.enter_soft_handoff().await;
    cells
        .bsc
        .config
        .traffic_assignment
        .soft_handoff
        .leg_acquire_timeout_ms = 0;
    cells.bsc.poll_soft_handoff().await;
    cells.complete().await;
    assert_eq!(
        cells
            .handoff()
            .history
            .back()
            .map(|entry| entry.event.clone()),
        Some(Event::LegRemoved {
            cell: TARGET_CELL,
            pilot_pn: TARGET_PILOT_PN,
            walsh_code: TARGET_WALSH,
            reason: LegRemovalReason::NeverHeard,
        })
    );
}

#[tokio::test]
async fn dropping_the_added_cell_releases_it() {
    let mut cells = TwoCells::new().await;
    cells.enter_soft_handoff().await;
    cells.report_pilots(cells.report(false, true, 0)).await;
    assert_eq!(cells.handoff().legs[0].state, LegState::Dropping);
    cells.complete().await;
    assert!(cells.handoff().legs.is_empty());
    assert_eq!(*cells.target.deallocated.lock(), [TARGET_WALSH]);
    assert_eq!(cells.bsc.mobiles[0].serving_cell, Some(cells.cell));
}

#[tokio::test]
async fn an_uncompleted_direction_is_sent_again_and_then_abandoned() {
    let mut cells = TwoCells::new().await;
    {
        let config = &mut cells.bsc.config.traffic_assignment.soft_handoff;
        config.completion_timeout_ms = 0;
        config.max_direction_attempts = 2;
    }
    cells.report_pilots(cells.report(true, true, 0)).await;
    let first = cells.pending_direction();

    cells.bsc.poll_soft_handoff().await;
    let pending = cells.handoff().pending.as_ref().expect("still outstanding");
    assert_eq!(pending.attempts, 2);
    assert_eq!(pending.message.hdm_seq, first.hdm_seq);

    cells.bsc.poll_soft_handoff().await;
    assert!(cells.handoff().pending.is_none());
    assert!(cells.handoff().legs.is_empty());
    assert_eq!(*cells.target.deallocated.lock(), [TARGET_WALSH]);

    // The pilot is not added again straight away.
    cells.report_pilots(cells.report(true, true, 0)).await;
    assert!(cells.handoff().legs.is_empty());
}

#[tokio::test]
async fn a_leg_with_no_good_reverse_frames_is_dropped() {
    let mut cells = TwoCells::new().await;
    cells.enter_soft_handoff().await;
    cells
        .bsc
        .config
        .traffic_assignment
        .soft_handoff
        .leg_acquire_timeout_ms = 0;
    cells.bsc.poll_soft_handoff().await;
    assert_eq!(cells.handoff().legs[0].state, LegState::Dropping);
    let message = cells.pending_direction();
    assert_eq!(message.pilots.len(), 1);
    assert_eq!(message.pilots[0].pilot_pn, cells.serving_pn());
}

#[tokio::test]
async fn a_cell_that_loses_its_leg_leaves_the_call_on_the_other() {
    let mut cells = TwoCells::new().await;
    cells.enter_soft_handoff().await;

    // The added cell asks to release: the call stays where it is.
    assert!(cells.bsc.handoff_leg_lost(TARGET_CELL, TARGET_WALSH).await);
    assert!(cells.handoff().legs[0].lost);
    assert!(cells.bsc.mobiles[0].traffic_channel.is_some());
    cells.bsc.poll_soft_handoff().await;
    assert_eq!(cells.handoff().legs[0].state, LegState::Dropping);
}

#[tokio::test]
async fn losing_the_original_cell_moves_the_call_instead_of_clearing_it() {
    let mut cells = TwoCells::new().await;
    cells.enter_soft_handoff().await;
    assert!(
        cells
            .bsc
            .handoff_leg_lost(cells.cell, cells.walsh_code)
            .await
    );
    assert_eq!(cells.bsc.mobiles[0].serving_cell, Some(TARGET_CELL));
    assert_eq!(
        cells.bsc.mobiles[0].current_traffic_walsh(),
        Some(TARGET_WALSH)
    );
    assert_eq!(*cells.serving.deallocated.lock(), [cells.walsh_code]);
    let message = cells.pending_direction();
    assert_eq!(message.pilots.len(), 1);
    assert_eq!(message.pilots[0].pilot_pn, TARGET_PILOT_PN);
}

#[tokio::test]
async fn a_call_on_one_cell_is_cleared_when_that_cell_loses_it() {
    let mut cells = TwoCells::new().await;
    assert!(
        !cells
            .bsc
            .handoff_leg_lost(cells.cell, cells.walsh_code)
            .await
    );
}

#[tokio::test]
async fn teardown_releases_every_cell() {
    let mut cells = TwoCells::new().await;
    cells.enter_soft_handoff().await;
    cells
        .bsc
        .teardown_traffic_channel(cells.cell, cells.walsh_code)
        .await;
    assert_eq!(*cells.target.deallocated.lock(), [TARGET_WALSH]);
    assert_eq!(*cells.serving.deallocated.lock(), [cells.walsh_code]);
}

#[tokio::test]
async fn the_active_set_size_setting_limits_or_disables_soft_handoff() {
    let mut cells = TwoCells::new().await;
    cells
        .bsc
        .config
        .traffic_assignment
        .soft_handoff
        .max_active_set = 1;
    cells.report_pilots(cells.report(true, true, 0)).await;
    assert!(cells.target.leg_requests.lock().is_empty());
    assert!(cells.handoff().pending.is_none());
}

#[tokio::test]
async fn a_cell_that_refuses_the_leg_leaves_the_call_unchanged() {
    let mut cells = TwoCells::new().await;
    *cells.target.refuse_legs.lock() = true;
    cells.report_pilots(cells.report(true, true, 0)).await;
    assert!(cells.handoff().legs.is_empty());
    assert!(cells.handoff().pending.is_none());
}

#[tokio::test]
async fn a_data_call_ignores_pilot_reports() {
    let mut cells = TwoCells::new().await;
    cells.bsc.mobiles[0]
        .traffic_channel
        .as_mut()
        .expect("traffic channel")
        .packet_session_id = Some("session".to_string());
    cells.report_pilots(cells.report(true, true, 0)).await;
    assert!(cells.target.leg_requests.lock().is_empty());
}

#[tokio::test]
async fn a_pilot_report_on_the_traffic_channel_reaches_the_handoff_logic() {
    let mut cells = TwoCells::new().await;
    let mut event = super::tests::test_access_event();
    event.message_id = MessageId::Psmm;
    event.msg_type_name = "Pilot Strength Measurement Message".to_string();
    event.msg_seq = Some(3);
    event.ack_req = true;
    event.traffic_walsh_code = Some(cells.walsh_code);
    event.cell = Some(cells.cell);
    event.decoded_l3 = Some(AccessMessage::PilotStrengthMeasurement(
        cells.report(true, true, 0),
    ));
    cells
        .bsc
        .handle_traffic_event(cells.cell, cells.walsh_code, &event)
        .await;
    assert_eq!(cells.handoff().legs.len(), 1);
    assert_eq!(cells.handoff().last_reverse_msg_seq, Some(3));
}

#[tokio::test]
async fn a_report_during_an_outstanding_direction_is_handled_after_it() {
    let mut cells = TwoCells::new().await;
    cells.report_pilots(cells.report(true, true, 0)).await;
    // The mobile already wants the original cell gone.
    cells.report_pilots(cells.report(true, false, 0)).await;
    assert_eq!(cells.pending_direction().pilots.len(), 2);
    cells.complete().await;
    let message = cells.pending_direction();
    assert_eq!(message.pilots.len(), 1);
    assert_eq!(message.pilots[0].pilot_pn, TARGET_PILOT_PN);
}

#[tokio::test]
async fn a_failed_frame_waits_a_bounded_time_for_the_other_cell() {
    let mut cells = TwoCells::new().await;
    cells.enter_soft_handoff().await;
    for fsn in 1..=4 {
        cells.serving.receive(cells.walsh_code, fsn, true);
        cells.target.receive(TARGET_WALSH, fsn, true);
        cells.bsc.poll_reverse_bearer_preambles().await;
    }
    let frames = |cells: &TwoCells| cells.handoff().selector.handed_on;
    assert_eq!(frames(&cells), 4);
    // The serving cell fails frame 5 and the target reports it late.
    cells.serving.receive(cells.walsh_code, 5, false);
    cells.bsc.poll_reverse_bearer_preambles().await;
    assert_eq!(
        frames(&cells),
        4,
        "the failed frame waits for the other cell"
    );
    tokio::time::sleep(Duration::from_millis(20)).await;
    cells.bsc.poll_reverse_bearer_preambles().await;
    let after_wait = frames(&cells);
    assert_eq!(after_wait, 5, "the wait ends without the other cell");
    cells.target.receive(TARGET_WALSH, 5, true);
    cells.bsc.poll_reverse_bearer_preambles().await;
    assert_eq!(
        frames(&cells),
        after_wait,
        "the late copy is not handed on again"
    );
}

/// The request crosses the real Abis encoding to a BTS agent, which must
/// start the channel without an assignment message.
#[tokio::test]
async fn a_bts_starts_a_soft_handoff_leg_from_the_abis_setup_alone() {
    use cdma_bts::bts::{ChannelRegistry, TrafficChannelPool, WalshAllocator};

    for (for_rc, service_option, expected_delay_chips) in [
        (1u8, SERVICE_OPTION_EVRC, 9u32),
        (2, cdma_common::consts::SERVICE_OPTION_QCELP13, 9),
        (3, SERVICE_OPTION_EVRC, 9),
    ] {
        let traffic_channels: TrafficChannelPool = Arc::new(ChannelRegistry::new());
        let traffic_rx_pool = Arc::new(Mutex::new(Vec::new()));
        let client = super::tests::test_bts_client(
            Arc::new(Mutex::new(WalshAllocator::new())),
            traffic_channels.clone(),
            traffic_rx_pool.clone(),
            Arc::new(Mutex::new(Vec::new())),
        );
        let handle = client
            .allocate_handoff_leg(HandoffLegRequest {
                esn: 0x1234_5678,
                for_rc,
                rev_rc: for_rc,
                service_option: Some(service_option),
                privacy: None,
                private_active: false,
                serving_delay_100ns: 0,
                target_delay_100ns: 81,
            })
            .await
            .expect("the BTS takes the leg");
        assert!(
            traffic_channels.contains(handle.walsh_code),
            "RC{for_rc}: forward channel is transmitting"
        );
        let requests = traffic_rx_pool.lock();
        let request: &cdma_common::traffic::TrafficRxRequest = requests
            .iter()
            .find(|request: &&cdma_common::traffic::TrafficRxRequest| {
                request.walsh_code == handle.walsh_code
            })
            .unwrap_or_else(|| panic!("RC{for_rc}: reverse receiver is requested"));
        assert_eq!(request.assigned_rev_rc, for_rc, "RC{for_rc}");
        assert_eq!(request.esn, 0x1234_5678);
        assert_eq!(
            request.join.map(|join| join.expected_delay_chips),
            Some(expected_delay_chips),
            "RC{for_rc}: the receiver joins a call already in traffic"
        );
    }
}

#[tokio::test]
async fn an_unconfirmed_drop_still_releases_the_dead_leg() {
    let mut cells = TwoCells::new().await;
    cells.enter_soft_handoff().await;
    {
        let config = &mut cells.bsc.config.traffic_assignment.soft_handoff;
        config.leg_acquire_timeout_ms = 0;
        config.completion_timeout_ms = 0;
        config.max_direction_attempts = 1;
    }
    cells.bsc.poll_soft_handoff().await;
    assert_eq!(cells.handoff().legs[0].state, LegState::Dropping);
    // The mobile never answers.
    cells.bsc.poll_soft_handoff().await;
    assert!(cells.handoff().legs.is_empty());
    assert_eq!(*cells.target.deallocated.lock(), [TARGET_WALSH]);
    let message = cells.pending_direction_or_last_sent();
    assert_eq!(
        message.pilots.len(),
        1,
        "the final direction leaves the dead cell out"
    );
    assert_eq!(message.pilots[0].pilot_pn, cells.serving_pn());
}

#[tokio::test]
async fn a_private_call_adds_its_cell_on_the_private_long_code() {
    let mut cells = TwoCells::new().await;
    let privacy = std::sync::Arc::new(
        cdma_common::phy::long_code_privacy::LongCodePrivacy::new_private(0x1, 0x2),
    );
    cells.bsc.mobiles[0]
        .traffic_channel
        .as_mut()
        .expect("traffic channel")
        .long_code_privacy = Some(privacy);
    cells.report_pilots(cells.report(true, true, 0)).await;
    let requests = cells.target.leg_requests.lock().clone();
    assert_eq!(requests.len(), 1);
    assert!(requests[0].private_active);
    assert!(requests[0].privacy.is_some());
}

#[tokio::test]
async fn a_report_for_a_cell_that_attaches_later_still_adds_it() {
    let mut cells = TwoCells::new().await;
    let target_entry = cells
        .bsc
        .config
        .bts
        .get(TARGET_CELL)
        .expect("second cell is enrolled");
    target_entry.set_detached("restarting");
    cells.report_pilots(cells.report(true, true, 0)).await;
    assert!(cells.handoff().legs.is_empty(), "no cell has the pilot yet");

    cells.bsc.poll_soft_handoff().await;
    assert!(cells.handoff().legs.is_empty());

    target_entry.set_control(cells.target.clone());
    cells.bsc.poll_soft_handoff().await;
    assert_eq!(cells.handoff().legs.len(), 1);
    assert_eq!(cells.handoff().legs[0].cell, TARGET_CELL);
    assert!(cells.handoff().pending.is_some());

    // The stored report is used once.
    cells.complete().await;
    cells.bsc.poll_soft_handoff().await;
    assert_eq!(cells.target.leg_requests.lock().len(), 1);
}

#[tokio::test]
async fn the_cell_history_marks_an_access_on_a_different_cell_as_a_move() {
    use super::mobiles::CellHistoryKind;
    let mut cells = TwoCells::new().await;
    let serving = cells.cell;
    let ms = &mut cells.bsc.mobiles[0];
    ms.push_cell_history(serving, CellHistoryKind::Origination, Some(8), Vec::new());
    ms.push_cell_history(serving, CellHistoryKind::PageResponse, None, Vec::new());
    ms.push_cell_history(
        TARGET_CELL,
        CellHistoryKind::Registration { reg_type: 0 },
        Some(12),
        Vec::new(),
    );

    let moves: Vec<_> = ms
        .cell_history
        .iter()
        .map(|entry| entry.moved_from)
        .collect();
    assert_eq!(moves, [None, None, Some(serving)]);
    assert_eq!(ms.cell_history[2].pilot_strength, Some(12));
}
