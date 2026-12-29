use super::no_timelord_value;
use dg_xch_core::protocols::ProtocolMessageTypes;

// Code-discrimination unit: the harness must report the timelord frame ABSENT when a captured
// stream has it removed, and PRESENT when it is there — the same determination the live timelord
// loop makes (got = the stream carried a decodable NewPeakTimelord), reduced to the frame scan.
fn stream_has_peak_timelord(frame_types: &[u8]) -> bool {
    frame_types.contains(&(ProtocolMessageTypes::NewPeakTimelord as u8))
}

#[test]
fn reports_absent_when_peak_timelord_frame_removed() {
    // A realistic capture: NewSignagePoint(8), NewPeak(20), NewPeakTimelord(13), NewSignagePoint(8).
    let full = [8u8, 20, 13, 8];
    assert!(
        stream_has_peak_timelord(&full),
        "must detect NewPeakTimelord when present"
    );
    let removed: Vec<u8> = full.iter().copied().filter(|t| *t != 13).collect();
    assert!(
        !stream_has_peak_timelord(&removed),
        "must report ABSENT once the NewPeakTimelord frame is removed"
    );
}

#[test]
fn no_timelord_deliveries_are_summed_over_every_origin() {
    let body = "# TYPE fullnode_producer_timelord_delivery_total counter\n\
        fullnode_producer_timelord_delivery_total{origin=\"local\",result=\"no_timelord_peer\"} 2\n\
        fullnode_producer_timelord_delivery_total{origin=\"relayed\",result=\"no_timelord_peer\"} 5\n\
        fullnode_producer_timelord_delivery_total{origin=\"relayed\",result=\"sent\"} 9\n\
        other 3\n";
    assert_eq!(no_timelord_value(body), Some(7.0));
    // the family is exported and nothing was counted yet
    assert_eq!(
        no_timelord_value("# TYPE fullnode_producer_timelord_delivery_total counter\n"),
        Some(0.0)
    );
    // a node that does not export the family
    assert_eq!(no_timelord_value("nothing here\n"), None);
}
