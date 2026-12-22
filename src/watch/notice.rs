//! Telling the person at the desk.

use std::path::Path;

use serde_json::Value;

use crate::campaign::Campaign;
use crate::error::Res;
use crate::py::{obj, Obj};
use crate::watch::host::{call, has_program, owned, CALL_TIMEOUT};
use crate::watch::state::{editing, ledger, Fields};

/// How many notifications that did not go out are kept.
const KEPT_NOTICES: usize = 10;

/// A Windows toast from WSL, else notify-send. The result goes to the ledger.
pub fn notify(instance: &Path, text: &str) -> Res<bool> {
    let record = |sent: bool, error: Option<&str>| {
        let mut entry = obj([("notify", Value::from(text)), ("sent", Value::Bool(sent))]);
        if let Some(error) = error {
            entry.set("error", error);
        }
        ledger(instance, entry)
    };
    let command = if has_program("powershell.exe") {
        let quoted = text.replace('\'', "''");
        let script = format!(
            "Add-Type -AssemblyName System.Windows.Forms; \
             $n = New-Object System.Windows.Forms.NotifyIcon; \
             $n.Icon = [System.Drawing.SystemIcons]::Information; $n.Visible = $true; \
             $n.ShowBalloonTip(10000, 'progress-monitor', '{quoted}', 'Info'); \
             Start-Sleep -Seconds 5"
        );
        owned(&["powershell.exe", "-NoProfile", "-Command", &script])
    } else if has_program("notify-send") {
        owned(&["notify-send", "progress-monitor", text])
    } else {
        record(false, Some("no notifier"))?;
        return Ok(false);
    };
    match call(&command, None, CALL_TIMEOUT) {
        Ok(done) => {
            record(done.code == 0, None)?;
            Ok(done.code == 0)
        }
        Err(err) => {
            let text = err.described();
            // the ledger keeps the error's own text, without the name of its kind
            record(
                false,
                Some(text.split_once(": ").map_or(&text, |(_, why)| why)),
            )?;
            Ok(false)
        }
    }
}

/// Keep a notification that did not go out, so the next tick sends it again.
pub fn note_notice(state: &mut Obj, text: &str, sent: bool) {
    let mut notices: Vec<Value> = state
        .list("notices")
        .iter()
        .filter(|kept| kept.as_str() != Some(text))
        .cloned()
        .collect();
    if !sent {
        notices.push(Value::from(text));
        notices.drain(..notices.len().saturating_sub(KEPT_NOTICES));
    }
    state.set("notices", notices);
}

/// Tell the person and remember whether it went out.
pub fn tell(camp: &mut Campaign, text: &str) -> Res<()> {
    let sent = notify(&camp.dir, text)?;
    editing(camp, |_, state| {
        note_notice(state, text, sent);
        Ok(())
    })
}
