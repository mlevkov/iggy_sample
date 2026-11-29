use crate::error::{AppError, AppResult};

// =============================================================================
// Validation Constants
// =============================================================================

/// Maximum length for resource names (streams, topics).
///
/// This matches Iggy's internal limit for identifier length.
pub const MAX_NAME_LENGTH: usize = 255;

/// Maximum length for event type strings.
///
/// Chosen to be reasonably generous while preventing abuse.
/// Format recommendation: `domain.action` (e.g., `user.created`)
pub const MAX_EVENT_TYPE_LENGTH: usize = 256;

/// Minimum length for event type strings.
pub const MIN_EVENT_TYPE_LENGTH: usize = 1;

/// Maximum number of partitions per topic.
///
/// This is a reasonable limit to prevent misconfiguration.
/// Higher values are possible but likely indicate an error.
pub const MAX_PARTITIONS: u32 = 1000;

/// Minimum number of partitions per topic.
pub const MIN_PARTITIONS: u32 = 1;

/// Maximum length of a message partition key, in bytes.
///
/// The SDK's `Partitioning::messages_key` takes a key of 1 to 255 bytes and
/// refuses any other with a bare `InvalidCommand`.
pub const MAX_PARTITION_KEY_LENGTH: usize = 255;

/// Maximum consumer ID value.
///
/// While Iggy uses u32 for consumer IDs, we set a reasonable upper bound
/// to detect likely misconfigurations (e.g., passing garbage data).
/// This value (1 billion) is high enough for any realistic use case.
pub const MAX_CONSUMER_ID: u32 = 1_000_000_000;

/// Validate a resource name (stream or topic).
///
/// Rules:
/// - Must be between 1 and 255 characters
/// - Must start with an alphanumeric character
/// - Can contain alphanumeric characters, dots, underscores, and hyphens
/// - Cannot contain consecutive dots, underscores, or hyphens
/// - Cannot end with a dot, underscore, or hyphen
pub fn validate_resource_name(name: &str, resource_type: &str) -> AppResult<()> {
    // Check length
    if name.is_empty() {
        return Err(AppError::BadRequest(format!(
            "{resource_type} name cannot be empty"
        )));
    }

    if name.len() > MAX_NAME_LENGTH {
        return Err(AppError::BadRequest(format!(
            "{resource_type} name cannot exceed {MAX_NAME_LENGTH} characters"
        )));
    }

    // Check for valid characters and patterns
    let chars: Vec<char> = name.chars().collect();

    // Must start with alphanumeric (using .first() for defensive coding)
    if !chars.first().is_some_and(|c| c.is_ascii_alphanumeric()) {
        return Err(AppError::BadRequest(format!(
            "{resource_type} name must start with an alphanumeric character"
        )));
    }

    // Must end with alphanumeric
    if !chars.last().is_some_and(|c| c.is_ascii_alphanumeric()) {
        return Err(AppError::BadRequest(format!(
            "{} name must end with an alphanumeric character",
            resource_type
        )));
    }

    // Check each character and patterns
    let mut prev_special = false;
    for (i, &c) in chars.iter().enumerate() {
        let is_special = c == '.' || c == '_' || c == '-';

        if !c.is_ascii_alphanumeric() && !is_special {
            return Err(AppError::BadRequest(format!(
                "{resource_type} name contains invalid character '{c}' at position {i}. \
                 Only alphanumeric characters, dots, underscores, and hyphens are allowed"
            )));
        }

        // Check for consecutive special characters
        if is_special && prev_special {
            return Err(AppError::BadRequest(format!(
                "{resource_type} name cannot contain consecutive special characters at position {i}"
            )));
        }

        prev_special = is_special;
    }

    Ok(())
}

/// Validate partition count for a topic.
pub fn validate_partition_count(partitions: u32, resource_type: &str) -> AppResult<()> {
    if partitions < MIN_PARTITIONS {
        return Err(AppError::BadRequest(format!(
            "{resource_type} must have at least {MIN_PARTITIONS} partition"
        )));
    }

    if partitions > MAX_PARTITIONS {
        return Err(AppError::BadRequest(format!(
            "{resource_type} cannot have more than {MAX_PARTITIONS} partitions"
        )));
    }

    Ok(())
}

/// Validate an event type string.
///
/// Rules:
/// - Must be between 1 and 256 characters
/// - Must only contain printable ASCII characters (no control characters)
/// - Recommended format: `domain.action` (e.g., `user.created`, `order.shipped`)
pub fn validate_event_type(event_type: &str) -> AppResult<()> {
    // Check length
    if event_type.len() < MIN_EVENT_TYPE_LENGTH {
        return Err(AppError::BadRequest(
            "Event type cannot be empty".to_string(),
        ));
    }

    if event_type.len() > MAX_EVENT_TYPE_LENGTH {
        return Err(AppError::BadRequest(format!(
            "Event type cannot exceed {} characters (got {})",
            MAX_EVENT_TYPE_LENGTH,
            event_type.len()
        )));
    }

    // Check for control characters (non-printable ASCII)
    if let Some(pos) = event_type.chars().position(|c| c.is_control()) {
        return Err(AppError::BadRequest(format!(
            "Event type contains invalid control character at position {pos}"
        )));
    }

    Ok(())
}

/// Validate a partition ID for polling.
///
/// Iggy partitions are 0-indexed internally, so partition_id=0 is valid
/// and refers to the first partition. This validation is a no-op but exists
/// for consistency with other validation functions and potential future
/// constraints (e.g., maximum partition ID).
pub fn validate_partition_id(_partition_id: u32) -> AppResult<()> {
    // Iggy uses 0-indexed partitions, so all u32 values are technically valid.
    // The Iggy server will return an error if the partition doesn't exist.
    Ok(())
}

/// Validate a consumer ID for polling.
///
/// Consumer IDs must be between 1 and [`MAX_CONSUMER_ID`] (inclusive).
/// A consumer_id of 0 is invalid, and values above MAX_CONSUMER_ID
/// likely indicate a misconfiguration.
pub fn validate_consumer_id(consumer_id: u32) -> AppResult<()> {
    if consumer_id == 0 {
        return Err(AppError::BadRequest(
            "Consumer ID must be at least 1".to_string(),
        ));
    }
    if consumer_id > MAX_CONSUMER_ID {
        return Err(AppError::BadRequest(format!(
            "Consumer ID {} exceeds maximum of {}",
            consumer_id, MAX_CONSUMER_ID
        )));
    }
    Ok(())
}

/// Validate a poll message count.
///
/// The Iggy server rejects `count == 0` (`InvalidMessagesCount`); validating
/// at the HTTP boundary turns that client mistake into a 400 instead of the
/// misleading 500 the SDK error would map to.
pub fn validate_poll_count(count: u32) -> AppResult<()> {
    if count == 0 {
        return Err(AppError::BadRequest("count must be at least 1".to_string()));
    }
    Ok(())
}

/// Validate an optional message partition key.
///
/// A key is 1 to [`MAX_PARTITION_KEY_LENGTH`] bytes of UTF-8: bytes, not
/// characters, so a key of multi-byte characters reaches the limit sooner.
/// The SDK refuses any other key when the send is built; validating at the
/// HTTP boundary turns that client mistake into a 400 instead of the 500 the
/// SDK error would map to. No key at all is valid: the send is then balanced
/// across partitions.
pub fn validate_partition_key(partition_key: Option<&str>) -> AppResult<()> {
    let Some(key) = partition_key else {
        return Ok(());
    };
    if key.is_empty() {
        return Err(AppError::BadRequest(
            "partition_key cannot be empty; omit it for balanced partitioning".to_string(),
        ));
    }
    if key.len() > MAX_PARTITION_KEY_LENGTH {
        return Err(AppError::BadRequest(format!(
            "partition_key cannot exceed {MAX_PARTITION_KEY_LENGTH} bytes (got {})",
            key.len()
        )));
    }
    Ok(())
}

#[cfg(test)]
#[allow(clippy::unwrap_used, clippy::expect_used)]
mod tests {
    use super::*;
    use iggy::prelude::Partitioning;

    #[test]
    fn test_validate_partition_key_accepts_no_key_and_keys_of_1_to_255_bytes() {
        assert!(validate_partition_key(None).is_ok());
        assert!(validate_partition_key(Some("k")).is_ok());
        assert!(validate_partition_key(Some(&"k".repeat(MAX_PARTITION_KEY_LENGTH))).is_ok());
    }

    #[test]
    fn test_validate_partition_key_refuses_an_empty_key() {
        let error = validate_partition_key(Some("")).unwrap_err();
        assert!(matches!(&error, AppError::BadRequest(message) if message.contains("empty")));
    }

    #[test]
    fn test_validate_partition_key_refuses_a_key_over_255_bytes() {
        let key = "k".repeat(MAX_PARTITION_KEY_LENGTH + 1);
        let error = validate_partition_key(Some(&key)).unwrap_err();
        assert!(matches!(&error, AppError::BadRequest(message) if message.contains("(got 256)")));
    }

    #[test]
    fn test_validate_partition_key_counts_bytes_not_characters() {
        // "é" is two bytes in UTF-8: 127 of them are 254 bytes, 128 are 256.
        assert!(validate_partition_key(Some(&"é".repeat(127))).is_ok());
        assert!(validate_partition_key(Some(&"é".repeat(128))).is_err());
    }

    #[test]
    fn test_validate_partition_key_agrees_with_the_sdk() {
        // The gateway's rule must stay the SDK's: a key it accepts must build a
        // Partitioning, and one it refuses must be refused by the SDK too.
        for key in [
            String::new(),
            "k".to_string(),
            "k".repeat(MAX_PARTITION_KEY_LENGTH),
            "k".repeat(MAX_PARTITION_KEY_LENGTH + 1),
            "é".repeat(128),
        ] {
            assert_eq!(
                validate_partition_key(Some(&key)).is_ok(),
                Partitioning::messages_key_str(&key).is_ok(),
                "disagreement for a key of {} bytes",
                key.len()
            );
        }
    }

    #[test]
    fn test_poll_count_zero_rejected() {
        let result = validate_poll_count(0);
        assert!(result.is_err());
        assert!(matches!(result, Err(AppError::BadRequest(_))));
    }

    #[test]
    fn test_poll_count_positive_accepted() {
        assert!(validate_poll_count(1).is_ok());
        assert!(validate_poll_count(100).is_ok());
        assert!(validate_poll_count(u32::MAX).is_ok());
    }

    #[test]
    fn test_valid_names() {
        assert!(validate_resource_name("my-stream", "Stream").is_ok());
        assert!(validate_resource_name("my_stream", "Stream").is_ok());
        assert!(validate_resource_name("my.stream", "Stream").is_ok());
        assert!(validate_resource_name("stream123", "Stream").is_ok());
        assert!(validate_resource_name("a", "Stream").is_ok());
        assert!(validate_resource_name("test-stream_v2.0", "Stream").is_ok());
    }

    #[test]
    fn test_empty_name() {
        let result = validate_resource_name("", "Stream");
        assert!(result.is_err());
        assert!(result.unwrap_err().to_string().contains("cannot be empty"));
    }

    #[test]
    fn test_name_too_long() {
        let long_name = "a".repeat(256);
        let result = validate_resource_name(&long_name, "Stream");
        assert!(result.is_err());
        assert!(result.unwrap_err().to_string().contains("cannot exceed"));
    }

    #[test]
    fn test_invalid_start_character() {
        let result = validate_resource_name("-stream", "Stream");
        assert!(result.is_err());
        assert!(
            result
                .unwrap_err()
                .to_string()
                .contains("must start with an alphanumeric")
        );
    }

    #[test]
    fn test_invalid_end_character() {
        let result = validate_resource_name("stream-", "Stream");
        assert!(result.is_err());
        assert!(
            result
                .unwrap_err()
                .to_string()
                .contains("must end with an alphanumeric")
        );
    }

    #[test]
    fn test_invalid_characters() {
        let result = validate_resource_name("stream@name", "Stream");
        assert!(result.is_err());
        assert!(
            result
                .unwrap_err()
                .to_string()
                .contains("invalid character")
        );
    }

    #[test]
    fn test_consecutive_special_characters() {
        let result = validate_resource_name("stream--name", "Stream");
        assert!(result.is_err());
        assert!(
            result
                .unwrap_err()
                .to_string()
                .contains("consecutive special")
        );
    }

    #[test]
    fn test_valid_partition_counts() {
        assert!(validate_partition_count(1, "Topic").is_ok());
        assert!(validate_partition_count(100, "Topic").is_ok());
        assert!(validate_partition_count(1000, "Topic").is_ok());
    }

    #[test]
    fn test_invalid_partition_count_zero() {
        let result = validate_partition_count(0, "Topic");
        assert!(result.is_err());
        assert!(result.unwrap_err().to_string().contains("at least 1"));
    }

    #[test]
    fn test_invalid_partition_count_too_high() {
        let result = validate_partition_count(1001, "Topic");
        assert!(result.is_err());
        assert!(result.unwrap_err().to_string().contains("more than 1000"));
    }

    #[test]
    fn test_valid_event_types() {
        assert!(validate_event_type("user.created").is_ok());
        assert!(validate_event_type("order.shipped").is_ok());
        assert!(validate_event_type("a").is_ok());
        assert!(validate_event_type("UPPERCASE_EVENT").is_ok());
        assert!(validate_event_type("event-with-dashes").is_ok());
        assert!(validate_event_type("event_with_underscores").is_ok());
    }

    #[test]
    fn test_empty_event_type() {
        let result = validate_event_type("");
        assert!(result.is_err());
        assert!(result.unwrap_err().to_string().contains("cannot be empty"));
    }

    #[test]
    fn test_event_type_too_long() {
        let long_type = "a".repeat(257);
        let result = validate_event_type(&long_type);
        assert!(result.is_err());
        assert!(result.unwrap_err().to_string().contains("cannot exceed"));
    }

    #[test]
    fn test_event_type_control_characters() {
        let result = validate_event_type("event\nwith\nnewlines");
        assert!(result.is_err());
        assert!(
            result
                .unwrap_err()
                .to_string()
                .contains("control character")
        );
    }

    #[test]
    fn test_event_type_with_tab() {
        let result = validate_event_type("event\twith\ttabs");
        assert!(result.is_err());
        assert!(
            result
                .unwrap_err()
                .to_string()
                .contains("control character")
        );
    }

    #[test]
    fn test_valid_partition_ids() {
        // Iggy uses 0-indexed partitions, so all values are valid
        assert!(validate_partition_id(0).is_ok()); // First partition
        assert!(validate_partition_id(1).is_ok());
        assert!(validate_partition_id(10).is_ok());
        assert!(validate_partition_id(1000).is_ok());
        assert!(validate_partition_id(u32::MAX).is_ok());
    }

    #[test]
    fn test_valid_consumer_ids() {
        assert!(validate_consumer_id(1).is_ok());
        assert!(validate_consumer_id(100).is_ok());
        assert!(validate_consumer_id(1_000_000).is_ok());
        assert!(validate_consumer_id(MAX_CONSUMER_ID).is_ok());
    }

    #[test]
    fn test_invalid_consumer_id_zero() {
        let result = validate_consumer_id(0);
        assert!(result.is_err());
        assert!(result.unwrap_err().to_string().contains("at least 1"));
    }

    #[test]
    fn test_invalid_consumer_id_too_high() {
        let result = validate_consumer_id(MAX_CONSUMER_ID + 1);
        assert!(result.is_err());
        assert!(result.unwrap_err().to_string().contains("exceeds maximum"));
    }

    #[test]
    fn test_invalid_consumer_id_max_u32() {
        let result = validate_consumer_id(u32::MAX);
        assert!(result.is_err());
        assert!(result.unwrap_err().to_string().contains("exceeds maximum"));
    }
}
