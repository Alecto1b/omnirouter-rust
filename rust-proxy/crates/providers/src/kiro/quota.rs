use super::transport::auth;
use crate::native;
use omniroute_core::{error::UpstreamError, types::ProviderConnection};

use serde_json::{Value, json};
use std::time::Duration;

fn spent(v: &Value) -> Option<bool> {
    let used = v["currentUsageWithPrecision"]
        .as_f64()
        .or(v["currentUsage"].as_f64())?;
    let cap = v["usageLimitWithPrecision"]
        .as_f64()
        .or(v["usageLimit"].as_f64())?;
    if used < 0. || cap <= 0. {
        return None;
    }
    Some(used >= cap)
}
fn confirmed_exhausted(v: &Value) -> bool {
    if v["overageEnabled"] == true
        || v.pointer("/overageConfiguration/overageEnabled") == Some(&Value::Bool(true))
        || v.pointer("/overageConfiguration/overageStatus")
            .and_then(Value::as_str)
            .is_some_and(|s| s.eq_ignore_ascii_case("ENABLED"))
    {
        return false;
    }
    let mut saw = false;
    for row in v["usageBreakdownList"].as_array().into_iter().flatten() {
        if !matches!(
            row["resourceType"].as_str(),
            Some("CREDIT" | "CREDITS" | "AGENTIC_REQUEST")
        ) {
            continue;
        }
        saw = true;
        if spent(row) != Some(true) {
            return false;
        }
        if let Some(trial) = row.get("freeTrialInfo").filter(|t| !t.is_null())
            && !matches!(
                trial["freeTrialStatus"].as_str(),
                Some("EXPIRED" | "INACTIVE")
            )
            && spent(trial) != Some(true)
        {
            return false;
        }
        if let Some(bonuses) = row.get("bonuses") {
            let Some(bonuses) = bonuses.as_array() else {
                return false;
            };
            if bonuses.iter().any(|b| {
                !matches!(b["status"].as_str(), Some("EXPIRED" | "INACTIVE"))
                    && spent(b) != Some(true)
            }) {
                return false;
            }
        }
    }
    saw
}
pub(super) async fn check(
    client: &reqwest::Client,
    c: &ProviderConnection,
    endpoint: &str,
) -> Result<bool, UpstreamError> {
    let mut body = json!({"origin":"AI_EDITOR","resourceType":"AGENTIC_REQUEST"});
    if let Some(p) = native::property(c, "profileArn") {
        body["profileArn"] = json!(p);
    }
    let r = auth(client.post(endpoint), c)?
        .header("x-amz-target", "AmazonCodeWhispererService.GetUsageLimits")
        .json(&body)
        .header("content-type", "application/x-amz-json-1.0")
        .timeout(Duration::from_secs(10))
        .send()
        .await?;
    if r.status().as_u16() == 402 {
        return Ok(true);
    }
    if !r.status().is_success() {
        return Err(native::http_error(&r));
    }
    Ok(confirmed_exhausted(
        &native::limited_json(r, 1024 * 1024).await?,
    ))
}
#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn only_disables_on_confirmed_exhaustion() {
        let row = json!({"resourceType":"CREDIT","usageLimit":8,"currentUsage":8});
        assert!(confirmed_exhausted(&json!({"usageBreakdownList":[row]})));
        for v in [
            json!({}),
            json!({"usageBreakdownList":[{"resourceType":"CREDIT","usageLimit":0,"currentUsage":2}]}),
            json!({"usageBreakdownList":[row],"overageEnabled":true}),
            json!({"usageBreakdownList":[row,{"resourceType":"CREDIT","usageLimit":1,"currentUsage":0}]}),
        ] {
            assert!(!confirmed_exhausted(&v));
        }
        let mut trial = row.clone();
        trial["freeTrialInfo"] =
            json!({"freeTrialStatus":"ACTIVE","usageLimit":2,"currentUsage":1});
        assert!(!confirmed_exhausted(&json!({"usageBreakdownList":[trial]})));
    }
}
