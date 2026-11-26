use chrono::{Local, Utc};
use chrono_tz::Tz;
use rig::tool::{Tool, ToolContext, ToolExecutionError};
use rig_core::tool::Touches;
use serde::Deserialize;
use serde_json::json;

/// Returns the current time in the requested or host-local timezone.
#[derive(Clone)]
pub struct CurrentTimeTool;

#[derive(Deserialize)]
pub struct CurrentTimeArgs {
    #[serde(default)]
    timezone: Option<String>,
}

impl Tool for CurrentTimeTool {
    const NAME: &'static str = "current_time";

    type Args = CurrentTimeArgs;
    type Output = serde_json::Value;
    type Error = ToolExecutionError;

    fn description(&self) -> String {
        "Get the current time. Use an IANA timezone such as Asia/Shanghai or UTC when a \
         specific timezone is required; otherwise the host's local timezone is used. Returns \
         an RFC 3339 timestamp, UTC offset, and Unix time in seconds."
            .into()
    }

    fn parameters(&self) -> serde_json::Value {
        json!({
            "type": "object",
            "properties": {
                "timezone": {
                    "type": "string",
                    "description": "Optional IANA timezone, such as Asia/Shanghai or UTC. Defaults to the host's local timezone."
                }
            },
            "additionalProperties": false
        })
    }

    fn footprint(&self, _args: &Self::Args) -> Touches {
        Touches::Independent
    }

    async fn call(
        &self,
        _context: &mut ToolContext,
        args: CurrentTimeArgs,
    ) -> Result<Self::Output, Self::Error> {
        match args.timezone {
            Some(timezone) => {
                let zone = timezone.parse::<Tz>().map_err(|_| {
                    ToolExecutionError::invalid_args(format!("unknown IANA timezone: {timezone}"))
                })?;
                let now = Utc::now().with_timezone(&zone);
                Ok(json!({
                    "timezone": zone.name(),
                    "local": now.to_rfc3339(),
                    "utc_offset": now.format("%:z").to_string(),
                    "unix_timestamp": now.timestamp(),
                }))
            }
            None => {
                let now = Local::now();
                Ok(json!({
                    "timezone": "local",
                    "local": now.to_rfc3339(),
                    "utc_offset": now.format("%:z").to_string(),
                    "unix_timestamp": now.timestamp(),
                }))
            }
        }
    }
}
