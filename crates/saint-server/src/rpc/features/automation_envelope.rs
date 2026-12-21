//! The message an automation run sends (TypeScript `automation/runEnvelope.ts`).

use serde_json::Value;

use crate::agent_gateway::automation_tools::memory_for_envelope;

const TURN_SCOPE: &str = "Turn scope: this user message is the automation-dispatched turn. These automation-only completion duties do not carry into later manual follow-up turns.";
const OWNED_THREAD_SCOPE: &str = "Thread scope: this thread belongs to this automation and is reused by every run, so earlier runs are above and your work stays visible to the next one.";
const DRIVEN_THREAD_SCOPE: &str = "Thread scope: this is the thread the automation drives; it may also carry the user's own turns.";
const MEMORY_HEADER: &str = "Memory (persistent across runs — replace it via saint_update_automation_memory {\"memory\": \"...\"} before finishing):";
// Every mode may retire its own automation: the run-scoped authorization in
// saint_cancel_automation covers standalone runs, whose per-run thread owns nothing else.
const SELF_CANCEL: &str =
    "You may call saint_cancel_automation on this automation when it is no longer needed.";
const LOOP_REPORTING: &str = "Before finishing, call saint_report_automation_result. Use decision \"silent\" when nothing needs the user's attention; otherwise use \"notify\".";
const RUN_REPORTING: &str = "Before finishing, call saint_report_automation_result with a concise title and summary. Use decision \"notify\" unless the successful run genuinely requires no user attention.";

/// TypeScript `buildAutomationRunEnvelope`: the one message an automation run sends. It names
/// the automation and run, scopes the duties to this turn, carries the memory, and says how to
/// report back; the user's prompt follows the `---`.
pub(crate) fn build(
    definition: &Value,
    run: &Value,
    memory_content: &str,
    last_run_at: Option<&str>,
) -> String {
    let text = |value: &Value| value.as_str().unwrap_or_default().to_string();
    let mode = definition["mode"].as_str().unwrap_or("standalone");
    // A run that continues a thread leaves its work visible there, so it reports only what
    // the user still needs to see. A run with a thread to itself reports fully.
    let continues_thread = matches!(mode, "heartbeat" | "dedicated");
    let iteration = run["permissionSnapshot"]["iterationNumber"]
        .as_i64()
        .unwrap_or_else(|| definition["iterationCount"].as_i64().unwrap_or(0) + 1);
    let max = definition["maxIterations"]
        .as_i64()
        .map_or_else(|| "∞".to_string(), |max| max.to_string());
    let mut lines = vec![
        format!("Automation: {}", text(&definition["name"])),
        format!("Automation ID: {}", text(&definition["id"])),
        format!(
            "Run: {}, scheduled for {} (last run: {}, iteration {iteration}/{max})",
            text(&run["trigger"]["type"]),
            text(&run["scheduledFor"]),
            last_run_at.unwrap_or("never"),
        ),
        TURN_SCOPE.to_string(),
    ];
    if mode == "dedicated" {
        lines.push(OWNED_THREAD_SCOPE.to_string());
    } else if continues_thread {
        lines.push(DRIVEN_THREAD_SCOPE.to_string());
    }
    let reporting = if continues_thread {
        LOOP_REPORTING
    } else {
        RUN_REPORTING
    };
    lines.extend([
        MEMORY_HEADER.to_string(),
        memory_for_envelope(memory_content),
        String::new(),
        format!("{reporting} {SELF_CANCEL}"),
        String::new(),
        "---".to_string(),
        String::new(),
        text(&definition["prompt"]),
    ]);
    lines.join("\n")
}
