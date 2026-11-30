//! A provider failure is a closed category: the log line names it instead of the type.

use t3_provider::sensitive::ServiceError;

#[test]
fn a_service_error_logs_its_category() {
    assert_eq!(
        ServiceError::Unavailable.loggable().to_string(),
        "Unavailable"
    );
    assert_eq!(ServiceError::Storage.loggable().to_string(), "Storage");
    assert_eq!(ServiceError::Network.loggable().to_string(), "Network");
}
