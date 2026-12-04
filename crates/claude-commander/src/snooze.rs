use std::time::Duration;

use chrono::{DateTime, Local, NaiveDate, NaiveDateTime, NaiveTime, TimeDelta};
use color_eyre::eyre::{Result, WrapErr, eyre};
use reqwest::header::{COOKIE, SET_COOKIE};
use serde_json::{Value, json};

use crate::cli_args::SnoozeArgs;

fn duration(value: &str) -> Option<TimeDelta> {
    let (unit_start, _) = value.char_indices().next_back()?;
    let (count, unit) = value.split_at(unit_start);
    if !count.bytes().all(|byte| byte.is_ascii_digit()) {
        return None;
    }
    let count = count.parse::<i64>().ok()?;
    match unit {
        "m" => TimeDelta::try_minutes(count),
        "h" => TimeDelta::try_hours(count),
        "d" => TimeDelta::try_days(count),
        "w" => TimeDelta::try_weeks(count),
        _ => None,
    }
}

fn calendar_time(value: &str) -> Result<DateTime<Local>> {
    if let Ok(time) = DateTime::parse_from_rfc3339(value) {
        return Ok(time.with_timezone(&Local));
    }
    if let Some(zone) = value.get(16..)
        && (zone == "Z" || zone.starts_with(['+', '-']))
        && let Ok(time) = DateTime::parse_from_rfc3339(&format!("{}:00{zone}", &value[..16]))
    {
        return Ok(time.with_timezone(&Local));
    }
    if let Ok(date) = NaiveDate::parse_from_str(value, "%Y-%m-%d") {
        return date
            .and_time(NaiveTime::MIN)
            .and_local_timezone(Local)
            .earliest()
            .ok_or_else(|| {
                eyre!("Local midnight does not exist on that date. Include a time and offset.")
            });
    }
    let local = NaiveDateTime::parse_from_str(value, "%Y-%m-%dT%H:%M")
        .or_else(|_| NaiveDateTime::parse_from_str(value, "%Y-%m-%dT%H:%M:%S%.f"))
        .wrap_err("Use a calendar date or an ISO date-time with an optional offset.")?;
    local.and_local_timezone(Local).single().ok_or_else(|| {
        eyre!("The local wake time is ambiguous or does not exist. Include a time zone offset.")
    })
}

fn wake_time(args: &SnoozeArgs, now: DateTime<Local>) -> Result<DateTime<Local>> {
    let wake = if let Some(value) = args.duration.as_deref() {
        let duration =
            duration(value).ok_or_else(|| eyre!("Use a duration like 30m, 24h, 2d, or 1w."))?;
        now.checked_add_signed(duration)
            .ok_or_else(|| eyre!("The duration is too long."))?
    } else {
        calendar_time(
            args.until
                .as_deref()
                .ok_or_else(|| eyre!("Pass --for or --until."))?,
        )?
    };
    if wake <= now {
        return Err(eyre!("Choose a wake time in the future."));
    }
    Ok(wake)
}

pub async fn run(args: &SnoozeArgs) -> Result<()> {
    let wake = wake_time(args, Local::now())?;
    let port = std::env::var("CC_GUI_PORT").unwrap_or_default();
    let port = if port.trim().is_empty() {
        "43188"
    } else {
        port.trim()
    }
    .parse::<u16>()
    .ok()
    .filter(|port| *port > 0)
    .ok_or_else(|| eyre!("CC_GUI_PORT must be a valid port number."))?;
    let base = format!("http://127.0.0.1:{port}");
    let client = reqwest::Client::builder()
        .no_proxy()
        .redirect(reqwest::redirect::Policy::none())
        .timeout(Duration::from_secs(10))
        .build()?;
    let response = client.head(&base).send().await.wrap_err_with(|| {
        format!("Could not reach Commander GUI on {base}. Start it and try again.")
    })?;
    let cookie = response
        .headers()
        .get_all(SET_COOKIE)
        .iter()
        .filter_map(|value| value.to_str().ok()?.split(';').next())
        .find(|value| value.starts_with("cc_gui="));
    let cookie = cookie
        .filter(|_| response.status().is_success())
        .ok_or_else(|| eyre!("Commander GUI did not respond on {base}."))?;
    let mut payload = json!({ "until": wake.timestamp_millis() });
    if let Some(session) = &args.session {
        payload["session"] = json!(session);
    } else {
        let cwd = std::env::current_dir()?;
        payload["cwd"] =
            json!(cwd.to_str().ok_or_else(|| eyre!(
                "Pass --session when the worktree path is not valid UTF-8."
            ))?);
    }
    let response = client
        .post(format!("{base}/api/inbox/snooze"))
        .header(COOKIE, cookie)
        .json(&payload)
        .send()
        .await?;
    let success = response.status().is_success();
    let data: Value = response
        .json()
        .await
        .wrap_err("Invalid response from Commander GUI")?;
    if !success {
        return Err(eyre!(
            "{}",
            data["error"]
                .as_str()
                .unwrap_or("Could not snooze the session.")
        ));
    }
    let title = data["title"]
        .as_str()
        .ok_or_else(|| eyre!("Commander GUI did not return the snoozed session."))?;
    println!(
        "Snoozed {title} until {}.",
        wake.format("%Y-%m-%d %H:%M:%S %Z")
    );
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_a_duration_and_rejects_invalid_units() {
        assert_eq!(duration("24h"), TimeDelta::try_days(1));
        assert_eq!(duration("2d"), TimeDelta::try_hours(48));
        for invalid in ["", "4é", "4s", "-2h", "9999999999999999999w"] {
            assert_eq!(duration(invalid), None);
        }
    }

    #[test]
    fn parses_a_wake_date_and_offset() {
        assert_eq!(
            calendar_time("2027-01-04")
                .unwrap()
                .format("%Y-%m-%d %H:%M")
                .to_string(),
            "2027-01-04 00:00"
        );
        assert_eq!(
            calendar_time("2027-01-04T09:00:00+02:00").unwrap(),
            calendar_time("2027-01-04T07:00:00Z").unwrap()
        );
        assert_eq!(
            calendar_time("2027-01-04T09:00+02:00").unwrap(),
            calendar_time("2027-01-04T07:00Z").unwrap()
        );
        assert!(calendar_time("2027-02-30").is_err());
    }
}
