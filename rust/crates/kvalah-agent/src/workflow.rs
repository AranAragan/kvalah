//! Durable workflow states shared by the agent host and persisted chat format.
use crate::{context::prefix, runtime::now};
use regex::Regex;
use serde_json::{Value, json};
use std::{io, sync::LazyLock};

static EXE: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(r"(?i)\.exe|\bexe\b|исполняем|(?:приложен|программ|калькулятор).*(?:windows|виндовс)|приложен.*(?:рабоч.{0,12}стол|desktop)").unwrap()
});
static DESKTOP: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"(?i)рабоч.{0,12}стол|desktop").unwrap());

pub(crate) fn rows(value: &Value) -> &[Value] {
    value.as_array().map(Vec::as_slice).unwrap_or(&[])
}
pub(crate) fn text(value: &Value) -> &str {
    value.as_str().unwrap_or("")
}

pub fn task_for(chat: &mut Value, goal: &str, id: &str) {
    let exe = EXE.is_match(goal);
    let desktop = DESKTOP.is_match(goal);
    let w = &mut chat["workflow"];
    let contract = json!({"exe":exe,"desktop":desktop});
    if !w.is_object() {
        *w = json!({"id":id,"goal":goal,"phase":"inspect","revision":0,"steps":[],"changes":[],"checks":[],"managedFiles":{},"note":"","contract":contract,"created":now(),"history":[]});
    } else if w["phase"] == "completed" {
        append(
            w,
            "history",
            json!({"id":w["id"],"goal":w["goal"],"phase":"completed","finished":now()}),
            20,
        );
        w["id"] = json!(id);
        w["goal"] = json!(goal);
        w["steps"] = json!([]);
        w["checks"] = json!([]);
        w["note"] = json!("");
        w["contract"] = contract;
        w["created"] = json!(now());
        w["phase"] = json!(if w["inspection"].is_null() {
            "inspect"
        } else {
            "implement"
        });
    } else {
        w["contract"] = json!({"exe":exe||w["contract"]["exe"]==true,"desktop":desktop||w["contract"]["desktop"]==true});
        let existing = text(&w["goal"]);
        if !goal.is_empty() && !existing.contains(goal) {
            let joined = format!("{existing}\nДополнение: {goal}");
            let mut chars = joined.char_indices().rev();
            let cut = chars.nth(3999).map(|(at, _)| at).unwrap_or(0);
            w["goal"] = json!(&joined[cut..]);
        }
    }
}

pub fn update_plan(chat: &mut Value, args: &Value) -> io::Result<()> {
    let w = &mut chat["workflow"];
    if w["inspection"].is_null() {
        return Err(io::Error::other("Run inspect_project before planning."));
    }
    let steps:Vec<_>=rows(&args["steps"]).iter().enumerate().map(|(i,s)|json!({
        "id":(i+1).to_string(),"title":prefix(text(&s["title"]),300),"status":s["status"].as_str().unwrap_or("pending")
    })).collect();
    if steps.is_empty() || steps.len() > 20 {
        return Err(io::Error::other("steps must contain 1–20 titles"));
    }
    w["steps"] = json!(steps);
    w["note"] = json!(prefix(text(&args["note"]), 3000));
    if matches!(w["phase"].as_str(), Some("inspect" | "completed")) {
        w["phase"] = json!("implement");
    }
    Ok(())
}

pub fn assert_ready(chat: &Value) -> io::Result<()> {
    let w = &chat["workflow"];
    if w["inspection"].is_null() {
        return Err(io::Error::other(
            "First call inspect_project to read the project and applicable instructions.",
        ));
    }
    if rows(&w["steps"]).is_empty() {
        return Err(io::Error::other(
            "First call update_plan with concrete steps and acceptance checks.",
        ));
    }
    Ok(())
}

pub fn dirty(chat: &mut Value, note: &str) {
    let w = &mut chat["workflow"];
    if !w.is_object() {
        return;
    }
    w["revision"] = json!(w["revision"].as_u64().unwrap_or(0).saturating_add(1));
    w["phase"] = json!("implement");
    w["note"] = json!(note);
}

pub(crate) fn append(container: &mut Value, key: &str, record: Value, limit: usize) {
    if !container[key].is_array() {
        container[key] = json!([]);
    }
    let rows = container[key].as_array_mut().expect("array");
    rows.push(record);
    rows.drain(..rows.len().saturating_sub(limit));
}

pub(crate) fn render(chat: &Value) -> [(&'static str, String); 2] {
    let w = &chat["workflow"];
    let steps = rows(&w["steps"])
        .iter()
        .enumerate()
        .map(|(i, s)| {
            let status = text(&s["status"]);
            format!(
                "- [{}] {}. {} ({status})",
                if status == "done" { "x" } else { " " },
                i + 1,
                text(&s["title"])
            )
        })
        .collect::<Vec<_>>()
        .join("\n");
    let checks = rows(&w["checks"]);
    let checks = checks
        .iter()
        .skip(checks.len().saturating_sub(8))
        .map(|c| {
            format!(
                "- {} r{}: {}\n  {}",
                if c["passed"] == true { "PASS" } else { "FAIL" },
                c["revision"],
                text(&c["command"]),
                text(&c["message"])
            )
        })
        .collect::<Vec<_>>()
        .join("\n");
    let plan = format!("# Project plan\n\n{}\n\n{steps}\n", text(&w["goal"]));
    let status = format!(
        "# Project status\n\nPhase: {}\nRevision: {}\n\n{}\n\nChecks:\n{checks}\n",
        text(&w["phase"]),
        w["revision"],
        text(&w["note"])
    );
    [("PLAN.md", plan), ("STATUS.md", status)]
}

pub fn check_evidence(chat: &Value) -> io::Result<Vec<Value>> {
    let w = &chat["workflow"];
    if rows(&w["steps"]).is_empty() {
        return Err(io::Error::other("No project plan. Use update_plan first."));
    }
    let evidence: Vec<_> = rows(&w["checks"])
        .iter()
        .filter(|c| c["passed"] == true && c["revision"] == w["revision"])
        .cloned()
        .collect();
    if evidence.is_empty() {
        return Err(io::Error::other(
            "No successful verification for the current revision. Run verify_project.",
        ));
    }
    Ok(evidence)
}

pub fn finish(chat: &mut Value, summary: &str) {
    let w = &mut chat["workflow"];
    w["phase"] = json!("completed");
    w["note"] = json!(summary);
    if let Some(steps) = w["steps"].as_array_mut() {
        for step in steps {
            step["status"] = json!("done");
        }
    }
}

pub fn mark_reports_pending(chat: &mut Value) {
    if ["PLAN.md", "STATUS.md"]
        .into_iter()
        .all(|name| chat["workflow"]["managedFiles"][name].is_string())
    {
        chat["workflow"]["terminalReportPending"] = json!(true);
    }
}
