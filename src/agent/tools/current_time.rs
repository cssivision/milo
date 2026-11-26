use rig::tool::{Tool, ToolContext, ToolExecutionError};
use serde::Deserialize;
use serde_json::json;
use time::{OffsetDateTime, UtcOffset, format_description::well_known::Rfc3339};

/// Returns the current system time in the host's local timezone.
pub struct CurrentTimeTool;

#[derive(Deserialize)]
pub struct CurrentTimeArgs {}

impl Tool for CurrentTimeTool {
    const NAME: &'static str = "current_time";

    type Args = CurrentTimeArgs;
    type Output = serde_json::Value;
    type Error = ToolExecutionError;

    fn description(&self) -> String {
        "Get the current system time in the host's local timezone. Returns an RFC 3339 timestamp, UTC offset, and Unix time in seconds.".into()
    }

    fn parameters(&self) -> serde_json::Value {
        json!({
            "type": "object",
            "properties": {},
            "additionalProperties": false
        })
    }

    async fn call(
        &self,
        _context: &mut ToolContext,
        _args: CurrentTimeArgs,
    ) -> Result<Self::Output, Self::Error> {
        let offset = UtcOffset::current_local_offset()
            .map_err(|error| ToolExecutionError::other(error.to_string()))?;
        let now = OffsetDateTime::now_utc().to_offset(offset);
        let rfc3339 = now
            .format(&Rfc3339)
            .map_err(|error| ToolExecutionError::other(error.to_string()))?;

        Ok(json!({
            "local": rfc3339,
            "utc_offset": offset.to_string(),
            "unix_timestamp": now.unix_timestamp(),
        }))
    }
}
