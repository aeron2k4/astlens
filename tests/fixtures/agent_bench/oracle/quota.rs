use agent_fixture::limits::{request_quota, LimitError};

#[test]
fn invalid_explicit_overrides_are_rejected() {
    for value in [0, 65, u32::MAX] {
        assert_eq!(request_quota(4, Some(value)), Err(LimitError::InvalidOverride));
    }
}

#[test]
fn valid_boundaries_and_invalid_default_keep_semantics() {
    assert_eq!(request_quota(4, None), Ok(4));
    assert_eq!(request_quota(4, Some(1)), Ok(1));
    assert_eq!(request_quota(4, Some(64)), Ok(64));
    assert_eq!(request_quota(0, None), Err(LimitError::InvalidDefault));
    assert_eq!(request_quota(65, Some(3)), Err(LimitError::InvalidDefault));
}
