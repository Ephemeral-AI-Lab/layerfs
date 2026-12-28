//! The control-capacity read model: `{ open, limit }` round-trips the
//! daemon's answer and reads missing fields as zero.
use layerfs_protocol::daemon::CapacityModel;
use layerfs_protocol::sdk::SdkValue;

#[test]
fn the_typed_model_round_trips_its_wire_record() {
    let model = CapacityModel { open: 6, limit: 32 };
    let wire = model.to_sdk();
    assert_eq!(wire.get_int("open"), Some(6));
    assert_eq!(wire.get_int("limit"), Some(32));
    assert!(wire.get("admission").is_none());
    assert!(wire.get("retained").is_none());
    assert_eq!(CapacityModel::parse(&wire), model);
}

#[test]
fn a_missing_field_reads_as_zero() {
    let value = SdkValue::map([("open", SdkValue::Int(3))]);
    let model = CapacityModel::parse(&value);
    assert_eq!(model, CapacityModel { open: 3, limit: 0 });
    assert_eq!(
        CapacityModel::parse(&SdkValue::Null),
        CapacityModel::default()
    );
}
