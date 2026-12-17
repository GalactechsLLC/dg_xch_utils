use super::*;

#[test]
fn maintenance_is_serial_and_retries_without_a_new_sync_edge() {
    let controller = Arc::new(IndexMaintenance::default());
    let now = Instant::now();
    let build = controller.schedule_at(true, false, now).unwrap();
    assert_eq!(build.action, IndexAction::Build);
    assert!(controller.schedule_at(false, true, now).is_none());
    assert!(controller.schedule_at(true, false, now).is_none());
    build.finish(&Err(StoreError::Batch("interrupted".into())));
    assert!(controller.schedule_at(true, false, now).is_none());
    let retry = controller
        .schedule_at(true, false, now + Duration::from_secs(31))
        .unwrap();
    retry.finish(&Ok(true));
    assert!(
        controller
            .schedule_at(true, false, now + Duration::from_secs(32))
            .is_none()
    );
    let shed = controller
        .schedule_at(false, true, now + Duration::from_secs(32))
        .unwrap();
    assert_eq!(shed.action, IndexAction::Shed);
    assert!(
        controller
            .schedule_at(true, false, now + Duration::from_secs(32))
            .is_none()
    );
    shed.finish(&Ok(true));
    assert_eq!(
        controller
            .schedule_at(true, false, now + Duration::from_secs(33))
            .unwrap()
            .action,
        IndexAction::Build
    );
}

#[test]
fn partial_build_yields_to_catch_up_and_full_disk_delays_retry() {
    let controller = Arc::new(IndexMaintenance::default());
    let first = controller.schedule(true, false).unwrap();
    assert_eq!(first.finish(&Ok(false)), BETWEEN_INDEXES);
    let now = Instant::now();
    assert!(controller.schedule_at(true, false, now).is_none());
    assert!(
        controller
            .schedule_at(false, false, now + BETWEEN_INDEXES)
            .is_none()
    );
    let next = controller
        .schedule_at(true, false, now + BETWEEN_INDEXES)
        .unwrap();
    let full = StoreError::Io(std::io::ErrorKind::StorageFull.into());
    assert_eq!(next.finish(&Err(full)), DISK_FULL_RETRY);
    let now = Instant::now();
    assert!(controller.schedule_at(true, false, now + RETRY).is_none());
    assert!(
        controller
            .schedule_at(true, false, now + DISK_FULL_RETRY)
            .is_some()
    );
}

#[test]
fn full_disk_build_backoff_allows_shedding_without_resetting_the_build_retry() {
    let controller = Arc::new(IndexMaintenance::default());
    let build = controller.schedule(true, false).unwrap();
    let full = StoreError::Io(std::io::ErrorKind::StorageFull.into());
    assert_eq!(build.finish(&Err(full)), DISK_FULL_RETRY);
    let now = Instant::now();
    let shed = controller.schedule_at(false, true, now).unwrap();
    assert_eq!(shed.action, IndexAction::Shed);
    shed.finish(&Ok(true));
    assert!(controller.schedule_at(false, true, now + RETRY).is_none());
    assert!(controller.schedule_at(true, false, now + RETRY).is_none());
    assert_eq!(
        controller
            .schedule_at(true, false, now + DISK_FULL_RETRY)
            .unwrap()
            .action,
        IndexAction::Build
    );
}

#[test]
fn cancelling_maintenance_does_not_pin_the_controller() {
    let controller = Arc::new(IndexMaintenance::default());
    let now = Instant::now();
    drop(controller.schedule_at(true, false, now).unwrap());
    assert!(controller.schedule_at(true, false, now).is_none());
    assert!(
        controller
            .schedule_at(true, false, now + Duration::from_secs(31))
            .is_some()
    );
}
