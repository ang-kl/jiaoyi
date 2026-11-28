"""Deterministic HTML files and receipt-backed owner-only Telegram delivery."""
import datetime as dt
import hashlib
import html
import json
import math
import re
import threading
from pathlib import Path
import time
import urllib.error
import urllib.parse
import urllib.request
import uuid
from zoneinfo import ZoneInfo

from stop_loss_reviews import PREFIX as INTERNAL_REVIEW_PREFIX

SGT = ZoneInfo("Asia/Singapore")


def _incident_time(value):
    """Unknown/naive source clocks must not inherit the host timezone."""
    try:
        if isinstance(value, str):
            value = dt.datetime.fromisoformat(value.replace("Z", "+00:00"))
        if not isinstance(value, dt.datetime) or value.tzinfo is None:
            return "unknown"
        return value.astimezone(SGT).strftime("%d %b %Y %H:%M:%S SGT")
    except (TypeError, ValueError, OverflowError):
        return "unknown"


def _incident_goal(context):
    """Only qualified, supplied measurements support a numerical goal gap."""
    if not isinstance(context, dict):
        return "Goal progress unmeasured in this incident; no financial improvement is inferred."
    window = context.get("window") if isinstance(context.get("window"), dict) else context
    count, wins = window.get("count"), window.get("wins")
    qualified = context.get("verified") is True or context.get("history_complete") is True
    if not qualified or type(count) is not int or type(wins) is not int or not 0 <= wins <= count <= 20:
        return "Goal progress unmeasured: qualified latest-20 evidence was not supplied."
    if count < 20:
        return f"{wins}/{count} measured net wins; {20 - count} more fully closed positions needed for a 20-position window."
    gap = max(0, 15 - wins)
    text = f"Latest20: {wins}/20 net wins ({100 * wins / 20:.1f}%); gap to 15/20: {gap} net wins."
    payoff = window.get("realized_payoff")
    if type(payoff) in (int, float) and math.isfinite(payoff) and payoff >= 0:
        text += f" Realized payoff {payoff:.3f}; gap to 1.38: {max(0, 1.38 - payoff):.3f}."
    else:
        text += " Realized payoff unknown."
    return text + " Change attributable to this incident is unmeasured; overlapping windows are not independent."


def render_incident(incident, created_at=None):
    """Small factual report; no model, raw logs or inferred trading diagnosis."""
    created_at = created_at or dt.datetime.now(dt.timezone.utc).isoformat()
    esc = lambda value, limit=1600: html.escape(str(value)[:limit], quote=True)
    identity = str(incident.get("id", "unknown"))[:100]
    version = str(incident.get("version", 1))[:32]
    serial = "INC-" + identity + "-" + version
    # A deadline/resolution report can share an incident version; the stable
    # delivery key distinguishes those documents while retries keep one serial.
    if incident.get("_report_key"):
        serial += "-" + str(incident["_report_key"])[:8]
    number = 0
    def para(body):
        nonlocal number
        number += 1
        return "<p>[§" + esc(serial) + "." + str(number) + "] " + body + "</p>"
    def model_findings():
        fields = (("Model-reported analysis", "analysis_summary", 1200),
                  ("Model-reported checks", "analysis_checks", 600),
                  ("Model-reported owner decision", "owner_decision_summary", 400))
        findings = [(label, incident.get(key), limit) for label, key, limit in fields
                    if isinstance(incident.get(key), str) and incident[key].strip()]
        if not findings:
            return ""
        return (para("<b>Model-reported findings:</b> validation claims require independent test, CI and deployment receipts.")
                + "".join(para("<b>" + label + ":</b> " + esc(value, limit)) for label, value, limit in findings))
    evidence = incident.get("evidence")
    facts = []
    if isinstance(evidence, dict):
        for name, value in list(evidence.items())[:16]:
            if re.search(r"token|secret|password|balance|equity|money|cash|raw|stack|trace|log", str(name), re.I):
                continue
            if isinstance(value, (str, int, float, bool)) or value is None:
                facts.append("<li>" + esc(name, 100) + ": " + esc(value, 350) + "</li>")
            elif isinstance(value, list):
                facts.append("<li>" + esc(name, 100) + ": " + esc(", ".join(str(x)[:100] for x in value[:8]), 500) + "</li>")
    elif isinstance(evidence, list):
        facts = ["<li>" + esc(x, 500) + "</li>" for x in evidence[:12] if isinstance(x, str)]
    source_incident = incident.get("kind") == "sources_unavailable"
    source_rows = []
    receipts = incident.get("source_receipts")
    if source_incident and isinstance(receipts, dict):
        for route in ("/health", "/operations/reports"):
            receipt = receipts.get(route)
            if not isinstance(receipt, dict):
                continue
            state = "available" if receipt.get("ok") is True else "failed" if receipt.get("ok") is False else "unknown"
            status = receipt.get("http_status")
            result = "HTTP " + str(status) if type(status) is int and 100 <= status <= 599 else "HTTP unknown"
            error = receipt.get("error_code")
            if error in ("oversize", "invalid_json", "invalid_shape", "http", "timeout", "transport"):
                result += " · " + error
            elapsed = receipt.get("elapsed_ms")
            latency = str(elapsed) + "ms" if type(elapsed) in (int, float) and math.isfinite(elapsed) and elapsed >= 0 else "unknown"
            cells = (route, state, result, _incident_time(receipt.get("observed_at")),
                     _incident_time(receipt.get("last_success_at")), latency)
            source_rows.append("<tr>" + "".join("<td>" + esc(value) + "</td>" for value in cells) + "</tr>")
    source_table = ("<h2>Source fetch receipts</h2><table><tr><th>Route</th><th>State</th><th>HTTP/error</th>"
                    "<th>Observed</th><th>Last success</th><th>Latency</th></tr>"
                    + "".join(source_rows) + "</table>") if source_rows else ""
    scope = ("Service: jiaoyi public snapshots" if source_incident else "Account "
             + esc(incident.get("account_id", incident.get("account", "unknown")), 60) + " · "
             + esc(incident.get("strategy", "unknown"), 60) + " · " + esc(incident.get("symbol", "unknown"), 80))
    clocks = [("Broker event", incident.get("event_at")), ("Source evidence", incident.get("source_at")),
              ("Observer receipt", incident.get("received_at", incident.get("first_seen_at"))),
              ("Report creation", created_at),
              ("Analysis due", incident.get("analysis_due_at", incident.get("analysis_deadline", incident.get("deadline"))))]
    rows = "".join("<tr><td>" + esc(name) + "</td><td>" + esc(_incident_time(value)) + "</td></tr>" for name, value in clocks)
    document = ("<!doctype html><html lang=en><meta charset=utf-8><meta name=viewport content='width=device-width,initial-scale=1'>"
                "<title>Jiaoyi incident report</title><style>body{font:15px/1.5 system-ui;color:#15243a;max-width:840px;margin:24px auto;padding:0 16px}"
                "h1{font-size:22px}.goal{padding:12px;background:#edf4fc}table{border-collapse:collapse;width:100%}td{padding:6px;border-bottom:1px solid #ddd}p,li{overflow-wrap:anywhere}</style>"
                "<h1>№" + esc(serial) + " · " + esc(incident.get("kind", "abnormality"), 120) + "</h1>"
                + para("<b>" + esc(incident.get("severity", "unknown"), 30) + "</b> · " + scope)
                + "<div class=goal>" + para(esc(_incident_goal(incident.get("goal_context")))) + "</div>"
                + para(esc(incident.get("summary", "A material change was observed; its cause is not yet established.")))
                + "<ul>" + ("".join(facts) or "<li>Detailed evidence is unavailable; this is not a claim of absent risk.</li>") + "</ul>"
                + source_table
                + para("<b>Analysis:</b> " + esc(incident.get("analysis_state", incident.get("state", "pending")), 120)
                       + ". <b>Disposition:</b> " + esc(incident.get("disposition", "pending"), 200)
                       + ". <b>Next action:</b> " + esc(incident.get("next_action", "Bounded analysis pending; preserve existing protections."), 1000))
                + model_findings()
                + para("<b>Owner:</b> " + esc(incident.get("owner", "engineering coordinator"), 120)
                       + ". <b>Analysis job:</b> " + esc(incident.get("analysis_job", "not yet dispatched"), 60)
                       + ". <b>Repair job:</b> " + esc(incident.get("repair_job", "none"), 60))
                + "<table>" + rows + "</table>"
                + para("Source, receipt and delivery clocks differ. Missing evidence remains unknown. This report does not change orders, stops, sizing, account activation or owner-only policy.")
                + "</html>")
    return document


class DeliveryError(RuntimeError):
    def __init__(self, code, uncertain=False):
        super().__init__(code)
        self.uncertain = uncertain


def stamp(value):
    if isinstance(value, (int, float)):
        value = dt.datetime.fromtimestamp(value, dt.timezone.utc)
    elif isinstance(value, str):
        value = dt.datetime.fromisoformat(value.replace("Z", "+00:00"))
    return value.astimezone(SGT).strftime("%d %b %Y %H:%M SGT")


def render_directions(daily, account="Demo"):
    label = html.escape(account)
    if daily is None:
        return f"<h2>{label} S3 directions</h2><p>Awaiting the first completed Singapore day report.</p>"

    esc = lambda value: html.escape(str(value), quote=True)
    heading = f"<h2>{label} S3 directions · " + esc(daily["date_sgt"]) + " SGT</h2>"
    report = daily["report"]
    if daily["source_status"] != "ok" or report["status"] == "unavailable":
        if daily.get("source_limit"):
            return heading + "<p>The evidence exceeded the daily collection limit. Full counts are unavailable.</p>"
        return heading + "<p>Decision evidence was unavailable for this day.</p>"

    columns = ("band_break", "trend_pass", "pullback_confirmation", "submitted", "filled")
    rows = []
    reasons = []

    def counts(label, values):
        if values:
            items = ", ".join(f"{esc(key)} ({esc(n)})" for key, n in sorted(values.items()))
            reasons.append(f"<li>{esc(label)} · {items}</li>")

    for symbol, result in report["symbols"].items():
        for side in ("buy", "sell", "unknown"):
            stages = result[side]
            if side == "unknown" and not any(stages.get(key) for key in columns):
                continue
            cells = "".join("<td>" + (esc(stages[key]) if stages.get(key) is not None else "—")
                            + "</td>" for key in columns)
            observation = esc(result["observation"].replace("_", " "))
            rows.append(f"<tr><th>{esc(symbol)}</th><td>{side}</td>{cells}<td>{observation}</td></tr>")
        counts(symbol + " before signal evaluation", result["pre_signal_blocks"])
        for side, rejected in (result["evaluated_rejections"] or {}).items():
            counts(symbol + " " + side + " setup rejections", rejected)
        for side, rejected in (result.get("post_confirmation_reasons") or {}).items():
            counts(symbol + " " + side + " after confirmation", rejected)
        counts(symbol + " order outcomes", result["admission_results"])
        counts(symbol + " outcomes without a same-day trigger", result.get("admission_results_unpaired"))
        counts(symbol + " evidence gaps", result["evidence_notes"])

    breakout_rows = []
    for symbol, result in report.get("opening_range", {}).items():
        for side in ("buy", "sell", "unknown"):
            values = result[side]
            if not any(values.values()):
                continue
            cells = "".join(f"<td>{esc(values[k])}</td>" for k in ("crossed", "setup", "refused", "submitted", "acknowledged", "broker_rejected", "filled"))
            breakout_rows.append(f"<tr><th>{esc(symbol)}</th><td>{side}</td>{cells}</tr>")
        counts(symbol + " before opening-range crossing", result["before_cross"])
        for side, codes in (result["reasons"] or {}).items():
            counts(symbol + " " + side + " breakout refusals", codes)
        timing = result["timing"] or {}
        if timing.get("submissions"):
            counts(symbol + " submission preparation", timing["preparation"])
            for metric, summary in timing.items():
                if isinstance(summary, dict) and summary.get("n"):
                    counts(symbol + " " + metric, summary)
    breakout = ""
    if "opening_range" in report:
        breakout = ("<h3>Opening-range breakouts</h3><table><tr><th>Symbol</th><th>Side</th><th>Crossed</th>"
                    "<th>Setup</th><th>Refused before send</th><th>Submitted</th><th>Acknowledged</th><th>Broker rejected</th><th>Filled</th></tr>"
                    + "".join(breakout_rows) + "</table>" if breakout_rows else
                    "<h3>Opening-range breakouts</h3><p>No crossing, submission or fill recorded.</p>")
    readiness = report.get("readiness")
    if readiness:
        breakout += f'<h3>Feed sample · {esc(stamp(readiness["sampled_at"]))}</h3>'
        for symbol, sample in sorted(readiness["symbols"].items()):
            bars = sample.get("observed_minute_bars")
            warmup = "" if bars is None else f" · {esc(bars)}/62 minute bars"
            freshness = "fresh" if sample.get("fresh") is True else "stale or missing"
            breakout += f'<p>{esc(symbol)} · {esc(sample["state"])} · {freshness}{warmup}</p>'
    cash = report.get("realized")
    if cash is None and "realized" in report:
        breakout += "<p>Realized net is unavailable for this collection.</p>"
    if cash:
        coverage = "complete" if cash["history_covers_day"] else "incomplete"
        breakout += (f"<h3>Realized net on matched closing deals</h3><p>Broker history coverage {coverage}. "
                     f'Unattributed closing deals: {esc(cash["unattributed_closing_deals"])}.</p>')
        for group in cash["groups"]:
            net = "unavailable" if group["observed_net"] is None else f'{group["observed_net"]:.2f} USD'
            breakout += (f'<p>{esc(group["strategy"])} · {esc(group["symbol"])} {esc(group["side"])} · '
                         f'{esc(group["closing_deals"])} closes · {esc(net)}</p>')
    return (heading + "<p>Band and trend counts use distinct decision marks. Confirmations count setups. "
            "Submissions and fills count opening orders, including partial fills. Each stage uses its own "
            "recorded day, so an order can fill the day after submission. A dash means evidence is missing. "
            "Zero means no matching record was found.</p>"
            "<table><tr><th>Symbol</th><th>Side</th><th>Band break</th><th>Trend pass</th>"
            "<th>Pullback confirmed</th><th>Submitted</th><th>Filled</th><th>Evidence</th></tr>"
            + "".join(rows) + "</table>" + breakout
            + ("<details><summary>Blocks, rejections and evidence gaps</summary><ul>"
               + "".join(reasons) + "</ul></details>" if reasons else ""))


def render_session_comparison(demo, live):
    if not demo or not live or demo["date_sgt"] != live["date_sgt"]:
        return ""
    if any(day.get("source_status") != "ok" or "opening_range" not in day["report"] for day in (demo, live)):
        return ""
    by_session = {}
    for label, day in (("Demo", demo), ("Live", live)):
        for symbol, result in day["report"]["opening_range"].items():
            for event in result.get("sessions") or ():
                key = (event["open"], symbol, event["side"])
                observed = ", ".join(event["observations"])
                cost = event.get("estimated_round_trip_cost_bps")
                if cost is not None:
                    observed += f" · estimated cost {cost:.2f} bp"
                by_session.setdefault(key, {})[label] = observed
    if not by_session:
        return ""
    rows = []
    for (at, symbol, side), observed in sorted(by_session.items()):
        cells = (stamp(at), symbol, side, observed.get("Demo", "No matching record"),
                 observed.get("Live", "No matching record"))
        rows.append("<tr>" + "".join(f"<td>{html.escape(value)}</td>" for value in cells) + "</tr>")
    return ("<details><summary>Compare breakout sessions on Live and Demo</summary>"
            "<table><tr><th>Session (SGT)</th><th>Symbol</th><th>Side</th><th>Demo</th><th>Live</th></tr>"
            + "".join(rows) + "</table></details>")


def render(data):
    esc = lambda value: html.escape(str(value), quote=True)
    cutoff = dt.datetime.fromisoformat(data["until"].replace("Z", "+00:00")).astimezone(SGT)
    serial = esc(data.get("serial", "E-" + cutoff.strftime("%Y%m%d-%H%M%S")))
    def validation(job):
        value = job.get("tests")
        if not isinstance(value, str) or not value.strip() or value.strip() in (
                "No preserved test receipt", "No independently verified test receipt"):
            return None
        return value
    visible_jobs, superseded = [], 0
    for job in data.get("jobs", []):
        if (job.get("state") == "superseded" and not job.get("attempts", 0)
                and not any(job.get(key) for key in ("head", "pr", "merged"))
                and validation(job) is None):
            superseded += 1
        else:
            visible_jobs.append(job)
    housekeeping = ("<p>" + str(superseded) + " unattempted superseded queue records grouped; "
                    "detailed history remains in the worker queue.</p>") if superseded else ""
    jobs = "".join(
        "<tr><td>" + esc(j["id"]) + "</td><td>" + esc(j["state"]) + "</td><td>"
        + esc(j.get("summary", "No preserved model summary")) + "</td><td>"
        + esc(j.get("diagnostic", "")) + "</td></tr>" for j in visible_jobs)
    commits = "".join("<li><code>" + esc(c["sha"]) + "</code> " + esc(c["subject"]) + "</li>"
                      for c in data.get("commits", [])) or "<li>No merged commit observed in this window.</li>"
    notes = "".join("<li>" + esc(n) + "</li>" for n in data.get("notes", []))
    tests = "".join("<details><summary>Job " + esc(j["id"]) + " — reported validation</summary><p>"
                    + esc(validation(j)) + "</p></details>"
                    for j in visible_jobs if validation(j) is not None)
    document = ("<!doctype html><html lang=en><meta charset=utf-8><meta name=viewport content='width=device-width,initial-scale=1'>"
            "<title>Jiaoyi engineering report</title><style>body{font:15px/1.55 system-ui;margin:24px auto;max-width:960px;padding:0 16px;color:#15243a}"
            "h1{font-size:24px}h2{font-size:18px;margin-top:28px}table{border-collapse:collapse;width:100%;font-size:13px}td,th{padding:9px;border-bottom:1px solid #ccd5df;text-align:left;vertical-align:top}"
            ".flow{padding:16px;background:#edf4fc;border-radius:8px}code{overflow-wrap:anywhere}details{margin:12px 0}summary{cursor:pointer}p,li{overflow-wrap:anywhere}</style>"
            "<h1>№" + serial + " · Jiaoyi engineering change report</h1><p>Generated "
            + esc(stamp(dt.datetime.now(dt.timezone.utc))) + ". Evidence window: " + esc(stamp(data["since"])) + " → "
            + esc(stamp(data["until"])) + ". Evidence cutoffs are stated; attempts are not releases.</p>"
            "<p><b>Worker:</b> " + esc(data.get("state", "unknown")) + " · <b>SGT attempts:</b> "
            + esc(data.get("sessions", "unknown")) + "/" + esc(data.get("limit", "unknown")) + "</p>"
            "<p><b>Invariant benchmark:</b> each strategy/account's latest20 fully closed owned positions; "
            "≥73% net wins (15/20=75%) and the risk:reward objective1:1.38. Realized net payoff reference1.38 is measured separately from registered stop/target geometry. "
            "Fewer than20 is insufficient evidence; one passing overlapping window is not consistency.</p>"
            + render_directions(data.get("demo_s3_directions"))
            + render_directions(data.get("live_s3_directions"), "Live")
            + render_session_comparison(data.get("demo_s3_directions"), data.get("live_s3_directions"))
            + "<h2>Delivered changes on main</h2><ul>" + commits + "</ul>"
            "<h2>Worker attempts and unreleased candidates</h2><table><tr><th>Job</th><th>State</th><th>Candidate/result</th><th>Release diagnostic</th></tr>"
            + jobs + "</table>" + housekeeping + tests + "<h2>Changes added in this request / pending facts</h2><ul>" + notes + "</ul>"
            "<h2>AI engineering: how this works</h2><div class=flow>Persistent coordinator + SQLite queue → unprivileged Codex main agent → bounded sub-agents → scope checks + Git PR → exact-head CI → merge → Railway revision + behavior check</div>"
            "<p>The coordinator schedules work and holds release credentials. Model processes receive no GitHub, Railway, Telegram or broker credentials. "
            "Sub-agents need a persisted parent rollout; ephemeral execution broke that context. Explicit acceptance evidence now prevents a partial check from unlocking work. "
            "A proposed patch, a passing model-reported test, an accepted PR and a verified deployment are separate milestones.</p>"
            "<p>The allowance is a ceiling, not a quota. Unchanged material evidence skips automatic model work; "
            "new trade cohorts or material health/goal changes can trigger assessment. Unresolved retained proposals block fresh model attempts while reporting and CI polling continue.</p>"
            "<p>Reporting uses deterministic templates and a durable delivery outbox, independently of model work and trading exits. "
            "Only Telegram's positive message receipt marks a file delivered. A lost acknowledgement is held for review, rather than blindly resending a possible duplicate.</p>"
            "<h2>Token and hosting cost</h2><p>18 versus 4 allows 4.5× as many top-level attempts; it does not predict token usage. "
            "Retries, prompt size, reasoning and sub-agents affect consumption. The limit counts coordinator attempts, not every child call or token, and is not a money ceiling. "
            "ChatGPT/Codex plan authentication remains in use; no separately billed API route was added. This HTML renderer and Telegram delivery make zero LLM calls. "
            "Railway compute/storage costs remain separate. Failed attempts still consume allowance.</p>"
            "<p><small>Unknown evidence is not zero. No report changes entries, existing pre-orders, protective stops, sizing, account activation or owner-only decisions. "
            "Financial success and consistent latest-20 targets remain unproved.</small></p></html>")
    number = 0
    def paragraph(match):
        nonlocal number
        number += 1
        return match.group(0) + "[§" + serial + "." + str(number) + "] "
    return re.sub(r"<p>", paragraph, document)


def send_document(token, chat_id, filename, body, caption):
    if not token or not chat_id:
        raise DeliveryError("telegram_not_configured")
    boundary = "jiaoyi-" + uuid.uuid4().hex
    content = body.encode("utf-8")
    if len(content) > 5 * 1024 * 1024:
        raise DeliveryError("html_too_large")
    filename = Path(filename).name.replace('"', "").replace("\r", "").replace("\n", "")
    parts = []
    for name, value in (("chat_id", chat_id), ("caption", caption[:1024])):
        parts.append((f'--{boundary}\r\nContent-Disposition: form-data; name="{name}"\r\n\r\n{value}\r\n').encode())
    parts += [(f'--{boundary}\r\nContent-Disposition: form-data; name="document"; filename="{filename}"\r\nContent-Type: text/html; charset=utf-8\r\n\r\n').encode(), content,
              (f"\r\n--{boundary}--\r\n").encode()]
    request = urllib.request.Request("https://api.telegram.org/bot" + token + "/sendDocument",
        data=b"".join(parts), headers={"Content-Type": "multipart/form-data; boundary=" + boundary,
                                     "User-Agent": "jiaoyi-reports/1.0"}, method="POST")
    try:
        with urllib.request.urlopen(request, timeout=25) as response:
            result = json.loads(response.read(1024 * 1024))
    except urllib.error.HTTPError as error:
        raise DeliveryError("telegram_http_" + str(error.code), uncertain=error.code >= 500) from None
    except Exception:
        # A lost acknowledgement can follow a successful POST: do not replay blindly.
        raise DeliveryError("telegram_response_unknown", uncertain=True) from None
    if not isinstance(result, dict):
        raise DeliveryError("telegram_receipt_unknown", uncertain=True)
    receipt = result.get("result", {})
    if result.get("ok") is not True:
        raise DeliveryError("telegram_rejected")
    if not isinstance(receipt, dict) or not isinstance(receipt.get("message_id"), int):
        raise DeliveryError("telegram_receipt_unknown", uncertain=True)
    return receipt["message_id"]


def send_message(token, chat_id, text):
    """One short owner alert. No document, no retry storm."""
    if not token or not chat_id:
        raise DeliveryError("telegram_not_configured")
    body = urllib.parse.urlencode({
        "chat_id": chat_id,
        "text": text[:3500],
        "disable_web_page_preview": "true",
    }).encode()
    request = urllib.request.Request(
        "https://api.telegram.org/bot" + token + "/sendMessage",
        data=body, method="POST")
    try:
        with urllib.request.urlopen(request, timeout=20) as response:
            payload = json.loads(response.read().decode())
    except urllib.error.HTTPError as error:
        raise DeliveryError("telegram_http_" + str(error.code), uncertain=error.code >= 500) from None
    except (urllib.error.URLError, TimeoutError, json.JSONDecodeError):
        raise DeliveryError("telegram_response_unknown", uncertain=True) from None
    if not isinstance(payload, dict) or payload.get("ok") is not True:
        raise DeliveryError("telegram_rejected")
    message = (payload.get("result") or {}).get("message_id")
    if not isinstance(message, int) or message <= 0:
        raise DeliveryError("telegram_receipt_unknown", uncertain=True)
    return message


def collect(coordinator, hours=6, until=None):
    until = until or dt.datetime.now(dt.timezone.utc)
    since = until - dt.timedelta(hours=hours)
    with coordinator.store.connect() as db:
        jobs = [dict(r) for r in db.execute("SELECT * FROM jobs WHERE updated>=? AND updated<=? AND task NOT LIKE ? ORDER BY id LIMIT 100",
                                           (since.isoformat(), until.isoformat(), INTERNAL_REVIEW_PREFIX + "%"))]
        internal_review_count = db.execute(
            "SELECT count(*) FROM jobs WHERE updated>=? AND updated<=? AND task LIKE ?",
            (since.isoformat(), until.isoformat(), INTERNAL_REVIEW_PREFIX + "%")).fetchone()[0]
        for job in jobs:
            row = db.execute("SELECT detail FROM events WHERE kind='model_report' AND job=? ORDER BY id DESC LIMIT 1", (job["id"],)).fetchone()
            try:
                report = json.loads(row[0] if row else job.get("result") or "{}")
            except (ValueError, TypeError):
                report = {}
            job["summary"] = str(report.get("summary", "No preserved model summary; state is " + job["state"]))[:900]
            job["tests"] = str(report.get("tests", "No independently verified test receipt"))[:2200]
            job["diagnostic"] = ""
            if job["state"] == "failed":
                try:
                    job["diagnostic"] = json.dumps(coordinator.diagnose_job(job), ensure_ascii=False)[:1800]
                except Exception as error:
                    job["diagnostic"] = "Diagnostic unavailable: " + type(error).__name__
    commits = []
    repo = coordinator.config.root / "repository"
    if repo.exists():
        try:
            lines = coordinator.git("log", "origin/main", "--since=" + since.isoformat(), "--until=" + until.isoformat(),
                                    "--format=%h%x1f%s", "-30", cwd=repo).splitlines()
            commits = [{"sha": line.split("\x1f", 1)[0], "subject": line.split("\x1f", 1)[1]} for line in lines if "\x1f" in line]
        except Exception:
            pass
    notes = ["Model test summaries are claims until their CI/deployment receipts are verified.",
             "Telegram files use deterministic templates and confirmed delivery receipts; no extra AI inference.",
             "Internal stop-loss review jobs in this window: " + str(internal_review_count)
             + "; individual findings stay internal and are omitted from Telegram."]
    if coordinator.config.env.get("GH_TOKEN_EXPIRES_ON"):
        notes.append("Owner-reported worker GitHub token expiry date: " + coordinator.config.env["GH_TOKEN_EXPIRES_ON"]
                     + "; exact expiry instant was not supplied. Rotate before this date.")
    return {"since": since.isoformat(), "until": until.isoformat(), "state": coordinator.status()["state"],
            "sessions": coordinator.store.used(), "limit": coordinator.config.limit, "jobs": jobs, "commits": commits,
            "notes": notes, "internal_review_count": internal_review_count,
            "demo_s3_directions": coordinator.reporter.direction_reports.latest(),
            "live_s3_directions": coordinator.reporter.live_direction_reports.latest()}


class Reporter:
    def __init__(self, coordinator):
        self.coordinator = coordinator
        self.store = coordinator.store
        self.env = coordinator.config.env
        self.interval = int(self.env.get("ENGINEERING_TELEGRAM_INTERVAL_SECONDS", "21600"))
        if not 300 <= self.interval <= 86400:
            raise ValueError("engineering report interval outside range")
        with self.store.connect() as db:
            db.execute("CREATE TABLE IF NOT EXISTS engineering_report_delivery (id INTEGER PRIMARY KEY CHECK(id=1), next_due REAL NOT NULL, state TEXT NOT NULL, path TEXT, message_id INTEGER, last_error TEXT, retry_at REAL)")
            db.execute("INSERT OR IGNORE INTO engineering_report_delivery(id,next_due,state) VALUES(1,?,'waiting')", (time.time() + self.interval,))
        from market_validation import MarketValidation
        from monitoring.direction_schedule import DirectionReports
        self.market_validation = MarketValidation(coordinator)
        self.direction_reports = DirectionReports(coordinator)
        self.live_direction_reports = DirectionReports(coordinator, "live")

    def incident_telegram_enabled(self):
        return self.env.get("ENGINEERING_INCIDENT_TELEGRAM_ENABLED", "1") == "1"

    def publish_incident(self, incident):
        """Create a factual HTML report before optional receipt-backed delivery.

        The event ledger is the outbox. A persisted sending/uncertain state is
        deliberately not replayed after a lost acknowledgement or restart.
        """
        if not isinstance(incident, dict) or not incident.get("id"):
            raise ValueError("an incident identity is required")
        material = next((incident[name] for name in ("material_signature", "signature", "fingerprint", "version")
                         if incident.get(name) is not None), None)
        if material is None:
            material = {name: incident.get(name) for name in
                        ("kind", "severity", "account_id", "strategy", "symbol", "summary", "evidence", "goal_context")}
        identity = {"id": str(incident["id"])[:200], "material": material,
                    "version": incident.get("version", 1),
                    "phase": incident.get("report_phase", incident.get("phase", "initial")),
                    "analysis_state": incident.get("analysis_state", incident.get("state")),
                    "disposition": incident.get("disposition"), "repair_job": incident.get("repair_job")}
        encoded = json.dumps(identity, sort_keys=True, separators=(",", ":"), default=str, allow_nan=False)
        if len(encoded) > 32768:
            raise ValueError("incident material exceeds report bound")
        key = hashlib.sha256(encoded.encode()).hexdigest()
        created_at = dt.datetime.now(dt.timezone.utc).isoformat()
        reports = self.store.private / "incident-reports"
        reports.mkdir(mode=0o700, exist_ok=True)
        if reports.is_symlink():
            raise RuntimeError("incident report directory must not be a symlink")
        reports.chmod(0o700)
        path = reports / ("incident-" + key[:24] + ".html")
        # Normal SL reviews remain internal even if a caller supplies a high
        # severity. A failed protective action has its own incident kind.
        internal = incident.get("internal_only") is True or incident.get("kind") in (
            "stop_loss", "stop_loss_review", "normal_sl", "normal_loss")
        notify = (self.incident_telegram_enabled() and str(incident.get("severity", "")).lower() in ("critical", "high") and not internal
                  and self.env.get("TELEGRAM_BOT_TOKEN") and self.env.get("TELEGRAM_OWNER_CHAT_ID"))
        deferred = bool(notify and incident.get("defer_delivery") is True)
        receipt = {"key": key, "incident_id": str(incident["id"])[:200], "state": "pending",
                   "path": str(path), "created_at": created_at, "message_id": None,
                   "severity": str(incident.get("severity", "unknown"))[:30],
                   "notification_pending": deferred}
        with self.store.connect() as db:
            db.execute("BEGIN IMMEDIATE")
            row = db.execute("SELECT detail FROM events WHERE kind='incident_report_delivery' "
                             "AND json_valid(detail) AND json_extract(detail,'$.key')=? ORDER BY id DESC LIMIT 1", (key,)).fetchone()
            if row:
                return json.loads(row["detail"])
            document = render_incident({**incident, "_report_key": key}, created_at)
            if hasattr(self.coordinator, "safe_detail"):
                document = self.coordinator.safe_detail(document, len(document))
            path.write_text(document, encoding="utf-8")
            path.chmod(0o600)
            db.execute("INSERT INTO events(at,job,kind,detail) VALUES(?,NULL,'incident_report_delivery',?)",
                       (created_at, json.dumps(receipt, sort_keys=True)))
            receipt["state"] = "sending" if notify and not deferred else "created"
            if not notify:
                receipt["reason"] = ("incident_telegram_disabled" if not self.incident_telegram_enabled() else
                                     "internal_only" if internal or str(incident.get("severity", "")).lower() not in ("critical", "high") else "telegram_not_configured")
            db.execute("INSERT INTO events(at,job,kind,detail) VALUES(?,NULL,'incident_report_delivery',?)",
                       (created_at, json.dumps(receipt, sort_keys=True)))
        if notify and not deferred:
            receipt = self._send_incident(receipt, document)
        # Keep about50completed files. A pending/uncertain transport still needs
        # its factual document and must not be silently evicted behind the lane.
        for old in sorted(reports.glob("incident-*.html"), key=lambda item: item.stat().st_mtime)[:-50]:
            with self.store.connect() as db:
                row = db.execute("SELECT detail FROM events WHERE kind='incident_report_delivery' "
                                 "AND json_valid(detail) AND json_extract(detail,'$.path')=? ORDER BY id DESC LIMIT 1",
                                 (str(old),)).fetchone()
            saved = json.loads(row["detail"]) if row else {}
            if saved.get("notification_pending") or saved.get("state") in ("sending", "uncertain"):
                continue
            old.unlink()
        return receipt

    def incident_delivery_receipt(self, key):
        """Private delivery evidence for the coordinator's whitelisted status."""
        with self.store.connect() as db:
            row = db.execute("SELECT detail FROM events WHERE kind='incident_report_delivery' "
                             "AND json_valid(detail) AND json_extract(detail,'$.key')=? ORDER BY id DESC LIMIT 1", (key,)).fetchone()
        return json.loads(row["detail"]) if row else None

    def _send_incident(self, receipt, document=None):
        if not self.incident_telegram_enabled():
            receipt.update(state="created", notification_pending=False, reason="incident_telegram_disabled")
            self.store.event("incident_report_delivery", detail=json.dumps(receipt, sort_keys=True))
            return receipt
        path = Path(receipt["path"])
        # A receipt never grants access to arbitrary private files.
        expected = self.store.private / "incident-reports" / ("incident-" + receipt["key"][:24] + ".html")
        if path != expected or not path.is_file() or path.is_symlink():
            receipt.update(state="failed", notification_pending=False, error="incident_report_missing")
            self.store.event("incident_report_delivery", detail=json.dumps(receipt, sort_keys=True))
            return receipt
        try:
            message = send_document(self.env["TELEGRAM_BOT_TOKEN"], self.env["TELEGRAM_OWNER_CHAT_ID"],
                                    path.name, document if document is not None else path.read_text(),
                                    "Jiaoyi engineering incident · " + receipt.get("severity", "unknown") + " · HTML report")
            receipt.update(state="delivered", message_id=message,
                           delivered_at=dt.datetime.now(dt.timezone.utc).isoformat())
        except DeliveryError as error:
            receipt.update(state="uncertain" if error.uncertain else "failed", error=str(error)[:120])
        except Exception as error:
            # A POST may already have reached Telegram. Never replay unknowns.
            receipt.update(state="uncertain", error=type(error).__name__)
        receipt["notification_pending"] = False
        self.store.event("incident_report_delivery", detail=json.dumps(receipt, sort_keys=True))
        return receipt

    def incident_delivery_tick(self):
        """Claim one safely queued file; observation/creation never waits here."""
        muted = not self.incident_telegram_enabled()
        if not muted and not (self.env.get("TELEGRAM_BOT_TOKEN") and self.env.get("TELEGRAM_OWNER_CHAT_ID")):
            return None
        with self.store.connect() as db:
            db.execute("BEGIN IMMEDIATE")
            row = db.execute("""SELECT e.detail FROM events e JOIN (
                SELECT MAX(id) AS id FROM events
                WHERE kind='incident_report_delivery' AND json_valid(detail)
                GROUP BY json_extract(detail,'$.key')
              ) latest ON e.id=latest.id
              WHERE json_extract(e.detail,'$.state')='created'
                AND json_extract(e.detail,'$.notification_pending')=1
              ORDER BY e.id LIMIT 1""").fetchone()
            if row is None:
                return None
            receipt = json.loads(row["detail"])
            receipt.update(state="created" if muted else "sending", notification_pending=False)
            if muted:
                receipt["reason"] = "incident_telegram_disabled"
            db.execute("INSERT INTO events(at,job,kind,detail) VALUES(?,NULL,'incident_report_delivery',?)",
                       (dt.datetime.now(dt.timezone.utc).isoformat(), json.dumps(receipt, sort_keys=True)))
        return receipt if muted else self._send_incident(receipt)

    def incident_delivery_loop(self):
        """One independent transport lane; no model session or observer lock."""
        last_error = None
        while not self.coordinator.shutdown.is_set():
            try:
                self.incident_delivery_tick()
                last_error = None
            except Exception as error:
                code = type(error).__name__
                if code != last_error:
                    self.store.event("incident_report_delivery_error", detail=code)
                    last_error = code
            self.coordinator.shutdown.wait(1)

    def status(self):
        with self.store.connect() as db:
            row = dict(db.execute("SELECT next_due,state,message_id,last_error FROM engineering_report_delivery WHERE id=1").fetchone())
        return {"configured": bool(self.env.get("TELEGRAM_BOT_TOKEN") and self.env.get("TELEGRAM_OWNER_CHAT_ID")),
                "incident_telegram_enabled": self.incident_telegram_enabled(),
                "incident_report_destination": "telegram" if self.incident_telegram_enabled() else "saved_for_chat_review",
                "chat_push_configured": False,
                "interval_seconds": self.interval, "delivery": row,
                "market_validation": self.market_validation.status(),
                "source_sha256": hashlib.sha256(Path(__file__).read_bytes()).hexdigest()}

    def tick(self):
        if not self.status()["configured"]:
            return
        with self.store.connect() as db:
            row = dict(db.execute("SELECT * FROM engineering_report_delivery WHERE id=1").fetchone())
        current = time.time()
        if row["state"] in ("sending", "uncertain") or current < row["next_due"] or current < (row["retry_at"] or 0):
            return
        reports = self.store.private / "html-reports"
        reports.mkdir(mode=0o700, exist_ok=True)
        if row["path"]:
            path = Path(row["path"])
        else:
            path = reports / ("engineering-" + str(int(row["next_due"])) + ".html")
            path.write_text(render(collect(self.coordinator)), encoding="utf-8")
            path.chmod(0o600)
        with self.store.connect() as db:
            # Persist before POST. An interrupted send is uncertain on restart.
            db.execute("UPDATE engineering_report_delivery SET state='sending',path=? WHERE id=1", (str(path),))
        try:
            message = send_document(self.env["TELEGRAM_BOT_TOKEN"], self.env["TELEGRAM_OWNER_CHAT_ID"], path.name,
                                    path.read_text(), "Jiaoyi engineering · last six hours · HTML report")
        except DeliveryError as error:
            with self.store.connect() as db:
                db.execute("UPDATE engineering_report_delivery SET state=?,last_error=?,retry_at=? WHERE id=1",
                           ("uncertain" if error.uncertain else "retry", str(error), current + 900))
            return
        with self.store.connect() as db:
            db.execute("UPDATE engineering_report_delivery SET state='waiting',next_due=?,path=NULL,message_id=?,last_error=NULL,retry_at=NULL WHERE id=1",
                       (current + self.interval, message))
        self.store.event("telegram_report_delivered", detail="message_id=" + str(message))
        # Bound saved reports independently of the model transcript retention.
        for old in sorted(reports.glob("engineering-*.html"), key=lambda p: p.stat().st_mtime)[:-40]:
            old.unlink()

    def run(self):
        # Transport may wait on Telegram; factual incident creation runs in the
        # independent observer and must never inherit this network latency.
        threading.Thread(target=self.incident_delivery_loop, daemon=True).start()
        threading.Thread(target=self.market_validation.run, daemon=True).start()
        threading.Thread(target=self.direction_reports.run, args=(self.live_direction_reports,),
                         name="direction-reports", daemon=True).start()
        # Private read-only diagnostics explain retained failed proposals without
        # paying for another model attempt or exposing a public detail endpoint.
        for job in reversed(self.store.jobs(("failed",))[-10:]):
            try:
                diagnostic = self.coordinator.diagnose_job(job)
                print(json.dumps({"event": "engineering_release_diagnostic", "job": job["id"],
                                  "diagnostic": diagnostic}), flush=True)
            except Exception as error:
                self.store.event("telegram_diagnostic_error", job["id"], type(error).__name__)
        while not self.coordinator.shutdown.is_set():
            try:
                self.tick()
            except Exception as error:
                self.store.event("telegram_report_error", detail=type(error).__name__)
            try:
                self.cost_tick()
            except Exception as error:
                self.store.event("grok_cost_alert_error", detail=type(error).__name__)
            self.coordinator.shutdown.wait(30)

    def record_usage(self, model, input_tokens, output_tokens, cached_tokens=0, now=None):
        """Add one metered call. Price the model the response returned. № 17,637."""
        from decimal import Decimal
        from api_cost import SGT, estimate, notices
        if not (self.env.get("TELEGRAM_BOT_TOKEN") and self.env.get("TELEGRAM_OWNER_CHAT_ID")):
            return
        now = now or dt.datetime.now(SGT)
        added = estimate(model, input_tokens, output_tokens, cached_tokens)
        with self.store.connect() as db:
            db.execute(
                "CREATE TABLE IF NOT EXISTS grok_api_spend ("
                "id INTEGER PRIMARY KEY CHECK(id=1), usd TEXT NOT NULL, "
                "last_daily TEXT, notified_step INTEGER NOT NULL)")
            db.execute("INSERT OR IGNORE INTO grok_api_spend(id,usd,notified_step) VALUES(1,'0',0)")
            row = dict(db.execute("SELECT usd,last_daily FROM grok_api_spend WHERE id=1").fetchone())
        before = Decimal(row["usd"])
        after = before + added
        pending = [line for line in notices(before, after, now, row["last_daily"]) if "crossed $" in line]
        with self.store.connect() as db:
            db.execute("UPDATE grok_api_spend SET usd=? WHERE id=1", (format(after, "f"),))
        if pending:
            send_message(self.env["TELEGRAM_BOT_TOKEN"], self.env["TELEGRAM_OWNER_CHAT_ID"], "\n".join(pending))
            step = int(after // Decimal("10")) * 10
            with self.store.connect() as db:
                db.execute("UPDATE grok_api_spend SET notified_step=? WHERE id=1", (step,))

    def cost_tick(self, now=None):
        """11:00 SGT daily. A $10 step is sent by record_usage. № 17,635."""
        from decimal import Decimal
        from api_cost import SGT, notices
        if not (self.env.get("TELEGRAM_BOT_TOKEN") and self.env.get("TELEGRAM_OWNER_CHAT_ID")):
            return
        now = now or dt.datetime.now(SGT)
        with self.store.connect() as db:
            db.execute(
                "CREATE TABLE IF NOT EXISTS grok_api_spend ("
                "id INTEGER PRIMARY KEY CHECK(id=1), usd TEXT NOT NULL, "
                "last_daily TEXT, notified_step INTEGER NOT NULL)")
            db.execute("INSERT OR IGNORE INTO grok_api_spend(id,usd,notified_step) VALUES(1,'0',0)")
            row = dict(db.execute("SELECT usd,last_daily,notified_step FROM grok_api_spend WHERE id=1").fetchone())
        spent = Decimal(row["usd"])
        pending = [line for line in notices(spent, spent, now, row["last_daily"]) if "daily cost" in line]
        if not pending:
            return
        send_message(self.env["TELEGRAM_BOT_TOKEN"], self.env["TELEGRAM_OWNER_CHAT_ID"], "\n".join(pending))
        with self.store.connect() as db:
            db.execute("UPDATE grok_api_spend SET last_daily=? WHERE id=1", (now.astimezone(SGT).date().isoformat(),))
