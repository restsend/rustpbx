//! Shared helper: cross-event RWI contract assertions over a captured
//! webhook stream (Rust twin of event_schema.py::check_call_timeline).

use crate::common::webhook_capture::WebhookCapture;

/// One call's webhook envelope stream (body JSON as POSTed to the webhook
/// receiver: `{"call_id", "event": {...}, "event_type", ...}`).
pub struct RwiTimeline {
    call_id: String,
    events: Vec<serde_json::Value>,
}

impl RwiTimeline {
    /// Build from an already-captured envelope list (harness self-tests).
    pub fn from_events(call_id: &str, events: Vec<serde_json::Value>) -> Self {
        Self {
            call_id: call_id.to_string(),
            events,
        }
    }

    /// Collect every captured envelope belonging to `call_id`, in arrival
    /// order. Snapshot (clones) so later deliveries don't shift assertions.
    pub fn from_capture(capture: &WebhookCapture, call_id: &str) -> Self {
        let events = capture
            .received
            .lock()
            .unwrap()
            .iter()
            .filter(|v| v["call_id"].as_str() == Some(call_id))
            .cloned()
            .collect();
        Self {
            call_id: call_id.to_string(),
            events,
        }
    }

    pub fn event_count(&self) -> usize {
        self.events.len()
    }

    /// The call's captured envelopes in arrival order (exact-count audits).
    pub fn events(&self) -> &[serde_json::Value] {
        &self.events
    }

    fn etype<'a>(&self, ev: &'a serde_json::Value) -> &'a str {
        ev["event_type"].as_str().unwrap_or("")
    }

    /// Event payload — webhook envelopes nest fields under `event`.
    fn payload<'a>(&self, ev: &'a serde_json::Value) -> &'a serde_json::Value {
        if ev["event"].is_object() {
            &ev["event"]
        } else {
            ev
        }
    }

    fn first_index(&self, etype: &str) -> Option<usize> {
        self.events.iter().position(|e| self.etype(e) == etype)
    }

    /// The queue→agent call contract (see the module docs):
    ///
    /// * at least two `call_ringing` (leg-level + session-level) — and EVERY
    ///   one carries `agent_id == expected`; the historical gap was the
    ///   leg-level event losing attribution to the CC session-hook race;
    /// * ringings precede `queue_agent_offered`, which precedes
    ///   `queue_agent_connected`;
    /// * **Option-A dequeue contract**: `queue_left` is TERMINAL. Any
    ///   `queue_left{reason:"connected"}` must appear AFTER
    ///   `queue_agent_connected`, and the ringing window (first
    ///   `queue_agent_offered` → `queue_agent_connected`) must carry no
    ///   `queue_left` other than a legitimate mid-ring overflow stage
    ///   switch (`reason:"overflow"`). A `queue_left` fired at
    ///   assignment/ring time is the regression this guards;
    /// * `call_answered` DUAL: exactly ONE session-scoped duplicate (no
    ///   `leg_id`, attributed) + at least one leg-scoped answered with
    ///   `leg_role: "agent"` and the same attribution (the caller pickup may
    ///   add a legal leg-scoped `"caller"` answered — not required here);
    /// * `call_hangup` present and carrying `agent_id`;
    /// * attribution stability: any event carrying `agent_id` must carry the
    ///   expected value — it must never change mid-call.
    ///
    /// Panics with the full violation list (and the timeline) on failure.
    pub fn assert_queue_agent_contract(&self, expected_agent: &str) {
        let mut violations: Vec<String> = Vec::new();

        let ringings: Vec<&serde_json::Value> = self
            .events
            .iter()
            .filter(|e| self.etype(e) == "call_ringing")
            .collect();
        if ringings.len() < 2 {
            violations.push(format!(
                "expected >=2 call_ringing (leg-level + session-level), got {}",
                ringings.len()
            ));
        }
        for ev in &ringings {
            let scope = if self.payload(ev)["leg_id"].is_null() {
                "session-level"
            } else {
                "leg-level"
            };
            if self.payload(ev)["agent_id"].as_str() != Some(expected_agent) {
                violations.push(format!(
                    "call_ringing ({scope}) missing/wrong agent_id: {}",
                    self.payload(ev)["agent_id"]
                ));
            }
        }

        // Ordering.
        let idx = |t: &str| self.first_index(t);
        if let (Some(r), Some(o)) = (idx("call_ringing"), idx("queue_agent_offered")) {
            if r > o {
                violations.push("call_ringing arrived AFTER queue_agent_offered".into());
            }
        }
        if let (Some(o), Some(c)) = (idx("queue_agent_offered"), idx("queue_agent_connected")) {
            if o > c {
                violations.push("queue_agent_offered arrived AFTER queue_agent_connected".into());
            }
        }
        // A 486 rejection is dropped once the call connected (the busy signal
        // is ignored after connect), so any emitted rejection precedes the
        // winner's connected event. Rejections legitimately name a DIFFERENT
        // agent than the eventual winner (sequential re-dial), so unlike the
        // ringing checks this is presence/shape only — no attribution
        // equality.
        if let (Some(r), Some(c)) = (idx("queue_agent_rejected"), idx("queue_agent_connected")) {
            if r > c {
                violations.push("queue_agent_rejected arrived AFTER queue_agent_connected".into());
            }
        }

        // ── Option-A dequeue contract: `queue_left` is terminal ────────
        let connected_idx = idx("queue_agent_connected");
        for (i, ev) in self.events.iter().enumerate() {
            if self.etype(ev) != "queue_left" {
                continue;
            }
            let reason = self.payload(ev)["reason"].as_str().unwrap_or("");
            if reason == "connected" {
                match connected_idx {
                    None => violations.push(
                        "queue_left{reason:\"connected\"} present but queue_agent_connected never fired"
                            .into(),
                    ),
                    Some(c) if i < c => violations.push(format!(
                        "queue_left{{reason:\"connected\"}} fired BEFORE queue_agent_connected \
                         (index {i} < {c}) — assign/ring-time dequeue is a contract violation"
                    )),
                    _ => {}
                }
            } else if let (Some(o), Some(c)) = (idx("queue_agent_offered"), connected_idx) {
                // Inside the ringing window only an overflow stage switch may
                // legitimately leave (and re-join) the queue.
                if i > o && i < c && reason != "overflow" {
                    violations.push(format!(
                        "queue_left{{reason:\"{reason}\"}} fired inside the ringing window \
                         (offered → connected) — only overflow stage switches may"
                    ));
                }
            }
        }

        // call_answered DUAL contract: exactly one session-scoped duplicate
        // (no leg_id, attributed) + at least one leg-scoped answered for the
        // agent leg (leg_role "agent", same attribution). The caller pickup
        // may add a leg-scoped answered with leg_role "caller" — legal, not
        // required here (direct-dial flows differ).
        let answered: Vec<&serde_json::Value> = self
            .events
            .iter()
            .filter(|e| self.etype(e) == "call_answered")
            .collect();
        let session_answered: Vec<&&serde_json::Value> = answered
            .iter()
            .filter(|ev| self.payload(ev)["leg_id"].is_null())
            .collect();
        if session_answered.len() != 1 {
            violations.push(format!(
                "exactly ONE session-scoped call_answered expected, got {}",
                session_answered.len()
            ));
        }
        for ev in &session_answered {
            if self.payload(ev)["agent_id"].as_str() != Some(expected_agent) {
                violations.push(format!(
                    "session-scoped call_answered missing/wrong agent_id: {}",
                    self.payload(ev)["agent_id"]
                ));
            }
        }
        let agent_leg_answered: Vec<&&serde_json::Value> = answered
            .iter()
            .filter(|ev| {
                self.payload(ev)["leg_role"].as_str() == Some("agent")
                    && !self.payload(ev)["leg_id"].is_null()
            })
            .collect();
        if agent_leg_answered.is_empty() {
            violations.push(
                "no leg-scoped call_answered with leg_role \"agent\" — the agent \
                 leg's answer must carry its own leg identity"
                    .into(),
            );
        }
        for ev in &agent_leg_answered {
            if self.payload(ev)["agent_id"].as_str() != Some(expected_agent) {
                violations.push(format!(
                    "leg-scoped call_answered (agent) missing/wrong agent_id: {}",
                    self.payload(ev)["agent_id"]
                ));
            }
        }

        // Rejection shape: the event always names the agent (queue family —
        // no leg_role/client_ip: only the registration-home node's call_*
        // events carry those).
        for ev in self.events.iter().filter(|e| self.etype(e) == "queue_agent_rejected") {
            let p = self.payload(ev);
            if p["agent_id"].as_str().map(str::is_empty) != Some(false) {
                violations.push("queue_agent_rejected missing agent_id".into());
            }
        }

        // ── Join anchor + assignment-round pairing (skill-group flow) ────
        let indices_of = |t: &str| -> Vec<usize> {
            self.events
                .iter()
                .enumerate()
                .filter(|(_, e)| self.etype(e) == t)
                .map(|(i, _)| i)
                .collect()
        };
        let joined_list = indices_of("queue_joined");
        let assigned_list = indices_of("skill_group_agent_assigned");
        let offered_list = indices_of("queue_agent_offered");
        let no_answer_list = indices_of("queue_agent_no_answer");
        let left_list = indices_of("queue_left");

        if joined_list.is_empty() {
            violations.push("queue_joined missing from the timeline".into());
        } else if let Some(&first_assigned) = assigned_list.first() {
            if first_assigned < joined_list[0] {
                violations.push(
                    "skill_group_agent_assigned fired BEFORE queue_joined (assignment must \
                     follow the join anchor)"
                        .into(),
                );
            }
        }

        // Round pairing: with a CC adapter wired, every ringing round is
        // announced by an assignment. `offered` may be FEWER than assigned:
        // a 486 can arrive before any 180, so a rejected round has an
        // assignment but no `queue_agent_offered`.
        if !assigned_list.is_empty() {
            if offered_list.len() > assigned_list.len() {
                violations.push(format!(
                    "assignment/offering round mismatch: {} queue_agent_offered exceed \
                     {} skill_group_agent_assigned",
                    offered_list.len(),
                    assigned_list.len()
                ));
            }
            for &o in &offered_list {
                if !assigned_list.iter().any(|&a| a < o) {
                    violations.push(format!(
                        "queue_agent_offered at index {o} has no preceding \
                         skill_group_agent_assigned"
                    ));
                }
            }

            // Assignment rounds must count 1..N monotonically (no dupes/gaps).
            let attempts: Vec<u64> = assigned_list
                .iter()
                .filter_map(|&i| self.events[i]["event"]["attempt"].as_u64().or(
                    self.payload(self.events.get(i).unwrap())["attempt"].as_u64(),
                ))
                .collect();
                // (payload() handles both envelope shapes)
            let expected: Vec<u64> = (1..=attempts.len() as u64).collect();
            if attempts != expected {
                violations.push(format!(
                    "skill_group_agent_assigned.attempt must be 1..N monotonic, got {attempts:?}"
                ));
            }
        }

        // Terminal uniqueness: the standard flow leaves exactly once.
        if left_list.len() != 1 {
            violations.push(format!(
                "exactly one queue_left expected for the flow, got {}",
                left_list.len()
            ));
        }

        // Leg linkage: no-answer legs must be offered legs; the connect leg
        // must be the LAST offered leg (the winning round).
        let offered_legs: Vec<String> = offered_list
            .iter()
            .filter_map(|&i| self.payload(self.events.get(i).unwrap())["leg_id"].as_str().map(String::from))
            .collect();
        // Leg linkage: a NO-ANSWER leg must have been offered first (a ring
        // timeout implies the phone rang). Rejections are NOT checked: a 486
        // can arrive before any 180, so a rejected leg may have no offered
        // event.
        for &n in &no_answer_list {
            let leg = self.payload(self.events.get(n).unwrap())["leg_id"].as_str().map(String::from);
            if let Some(leg) = leg {
                if !offered_legs.contains(&leg) {
                    violations.push(format!(
                        "queue_agent_no_answer leg {leg} was never offered (leg linkage broken)"
                    ));
                }
            }
        }
        if let Some(c) = connected_idx {
            let connect_leg =
                self.payload(self.events.get(c).unwrap())["leg_id"].as_str().map(String::from);
            let last_offered_leg = offered_legs.last().cloned();
            if let (Some(cl), Some(ol)) = (connect_leg, last_offered_leg) {
                if cl != ol {
                    violations.push(format!(
                        "queue_agent_connected leg {cl} is not the last offered leg {ol}"
                    ));
                }
            }
        }

        // Leg-scoped hangups (f5faac1d): any call_hangup WITH a leg_id must
        // carry the attribution too (hangup_by/agent_id), not just the
        // session-scoped one.
        for ev in self.events.iter().filter(|e| self.etype(e) == "call_hangup") {
            let p = self.payload(ev);
            if !p["leg_id"].is_null() && p["agent_id"].as_str().map(str::is_empty) != Some(false) {
                violations.push(format!(
                    "leg-scoped call_hangup missing agent_id attribution: {p}"
                ));
            }
        }

        // Hangup attribution: the SESSION-level hangup must name the winning
        // agent. LEG-scoped hangups (f5faac1d) may name a failed-round agent
        // (e.g. the leg that rejected with 486 and tore down) — multi-agent
        // calls legitimately attribute different legs to different agents.
        let hangups: Vec<&serde_json::Value> = self
            .events
            .iter()
            .filter(|e| self.etype(e) == "call_hangup")
            .collect();
        if hangups.is_empty() {
            violations.push("call_hangup missing from the timeline".into());
        }
        for ev in &hangups {
            if self.payload(ev)["agent_id"].as_str() != Some(expected_agent)
                && self.payload(ev)["leg_id"].is_null()
            {
                violations.push(format!(
                    "session-level call_hangup missing/wrong agent_id: {}",
                    self.payload(ev)["agent_id"]
                ));
            }
        }

        // Stability: SUCCESS-round events must agree with the expected agent.
        // FAILED-round events (the rejected/no-answered assignment, its
        // offered ring and the leg-scoped teardown) legitimately name other
        // agents — a sequential re-dial tries alice before the winner bob.
        for ev in &self.events {
            let etype = self.etype(ev);
            if matches!(
                etype,
                "queue_agent_rejected"
                    | "skill_group_agent_rejected"
                    | "call_hangup"
                    | "skill_group_agent_assigned"
                    | "queue_agent_offered"
            ) {
                continue; // failed-round events: multi-agent by design
            }
            let aid = self.payload(ev)["agent_id"].as_str();
            if let Some(aid) = aid {
                if aid != expected_agent {
                    violations.push(format!(
                        "{etype} carries agent_id={aid}, expected {expected_agent} (attribution changed mid-call)"
                    ));
                }
            }
        }

        if violations.is_empty() {
            return;
        }
        panic!(
            "RWI timeline contract violations for call {}:\n  - {}\n timeline:\n{}",
            self.call_id,
            violations.join("\n  - "),
            self.render()
        );
    }

    /// queue\* ↔ skill_group\* PARITY: both families must describe the same
    /// queue story for this call. Downstream migrates analytics from `queue_*`
    /// to `skill_group_*` — this is the confidence contract that the two
    /// families never diverge.
    ///
    /// Skipped (no-op) when the timeline carries no `skill_group_*` events
    /// (plain queue deployments without the CC adapter).
    ///
    /// * `skill_group_call_joined` count ≥ `queue_joined` count — every queue
    ///   entry is announced. Requeue rounds after a ring terminal join AGAIN
    ///   (one join per round), so the count may legitimately exceed
    ///   `queue_joined`, but only within the round budget:
    ///   `≤ queue_joined + ring terminals + extra skill groups`.
    /// * `skill_group_agent_assigned` count == `queue_agent_offered` count
    /// * `skill_group_agent_no_answer` count == `queue_agent_no_answer`
    ///   count, same agents, same rounds (`attempt`)
    /// * `skill_group_agent_connected` count == `queue_agent_connected`
    ///   count, same agents
    /// * `skill_group_call_left{connected}` count == `queue_left{connected}`
    ///   count, each strictly AFTER its `skill_group_agent_connected`
    pub fn assert_skill_group_parity(&self) {
        let has_skill_events = self
            .events
            .iter()
            .any(|e| self.etype(e).starts_with("skill_group_"));
        if !has_skill_events {
            return; // plain queue, no CC adapter — nothing to pair.
        }

        let mut violations: Vec<String> = Vec::new();
        let count = |t: &str| {
            self.events
                .iter()
                .filter(|e| self.etype(e) == t)
                .count()
        };
        let agents_of = |t: &str| -> Vec<String> {
            self.events
                .iter()
                .filter(|e| self.etype(e) == t)
                .filter_map(|e| self.payload(e)["agent_id"].as_str().map(String::from))
                .collect()
        };

        // Join parity. Lower bound: every queue entry announced. Upper bound:
        // re-joins are budgeted — one per ring-terminal round (no-answer /
        // 486 reject re-dispatch) plus one per extra skill group (overflow);
        // anything beyond that means the join signal is spamming.
        let q_joined = count("queue_joined");
        let sg_joined = count("skill_group_call_joined");
        if sg_joined < q_joined {
            violations.push(format!(
                "join parity: {sg_joined} skill_group_call_joined cover fewer \
                 entries than {q_joined} queue_joined"
            ));
        }
        let ring_terminals =
            count("skill_group_agent_no_answer") + count("skill_group_agent_rejected");
        let mut joined_groups: Vec<String> = self
            .events
            .iter()
            .filter(|e| self.etype(e) == "skill_group_call_joined")
            .filter_map(|e| {
                self.payload(e)["skill_group_id"]
                    .as_str()
                    .map(String::from)
            })
            .collect();
        joined_groups.sort();
        joined_groups.dedup();
        let join_budget = q_joined + ring_terminals + joined_groups.len().saturating_sub(1);
        if sg_joined > join_budget {
            violations.push(format!(
                "join parity: {sg_joined} skill_group_call_joined exceed the \
                 round budget {join_budget} ({q_joined} queue_joined + \
                 {ring_terminals} ring terminals + {} extra groups)",
                joined_groups.len().saturating_sub(1)
            ));
        }

        // Assignment/offering parity: every ringing round is announced by an
        // assignment — `offered` can never EXCEED `assigned`. (The reverse
        // is legal: a 486 can arrive before any 180, so a rejected round
        // has an assignment but no `queue_agent_offered`.)
        let q_offered = count("queue_agent_offered");
        let sg_assigned = count("skill_group_agent_assigned");
        if q_offered > sg_assigned {
            violations.push(format!(
                "assignment parity: {q_offered} queue_agent_offered exceed \
                 {sg_assigned} skill_group_agent_assigned"
            ));
        }

        // No-answer parity: count, agents, rounds.
        let q_na_agents = agents_of("queue_agent_no_answer");
        let sg_na_agents = agents_of("skill_group_agent_no_answer");
        if q_na_agents.len() != sg_na_agents.len() {
            violations.push(format!(
                "no-answer parity: {} queue_agent_no_answer vs {} skill_group_agent_no_answer",
                q_na_agents.len(),
                sg_na_agents.len()
            ));
        } else {
            let attempts_of = |t: &str| -> Vec<u64> {
                self.events
                    .iter()
                    .filter(|e| self.etype(e) == t)
                    .filter_map(|e| self.payload(e)["attempt"].as_u64())
                    .collect()
            };
            if q_na_agents != sg_na_agents {
                violations.push(format!(
                    "no-answer agents diverge: queue={q_na_agents:?} skill_group={sg_na_agents:?}"
                ));
            }
            let q_att = attempts_of("queue_agent_no_answer");
            let sg_att = attempts_of("skill_group_agent_no_answer");
            if q_att != sg_att {
                violations.push(format!(
                    "no-answer rounds diverge: queue attempts={q_att:?} \
                     skill_group attempts={sg_att:?}"
                ));
            }
        }

        // Rejection parity: count + agents (rounds align by construction —
        // the same dial round emits both families back to back).
        let q_rej_agents = agents_of("queue_agent_rejected");
        let sg_rej_agents = agents_of("skill_group_agent_rejected");
        if q_rej_agents.len() != sg_rej_agents.len() {
            violations.push(format!(
                "rejection parity: {} queue_agent_rejected vs {} skill_group_agent_rejected",
                q_rej_agents.len(),
                sg_rej_agents.len()
            ));
        } else if q_rej_agents != sg_rej_agents {
            violations.push(format!(
                "rejection agents diverge: queue={q_rej_agents:?} skill_group={sg_rej_agents:?}"
            ));
        }

        // Connect parity: count + agents.
        let q_conn = agents_of("queue_agent_connected");
        let sg_conn = agents_of("skill_group_agent_connected");
        if q_conn.len() != sg_conn.len() {
            violations.push(format!(
                "connect parity: {} queue_agent_connected vs {} skill_group_agent_connected",
                q_conn.len(),
                sg_conn.len()
            ));
        } else if q_conn != sg_conn {
            violations.push(format!(
                "connect agents diverge: queue={q_conn:?} skill_group={sg_conn:?}"
            ));
        }

        // Terminal parity (connected path).
        let q_left_conn = self
            .events
            .iter()
            .filter(|e| self.etype(e) == "queue_left")
            .filter(|e| self.payload(e)["reason"].as_str() == Some("connected"))
            .count();
        let sg_left = self.events.iter().filter(|e| self.etype(e) == "skill_group_call_left");
        let sg_left_conn = sg_left
            .clone()
            .filter(|e| self.payload(e)["reason"].as_str() == Some("connected"))
            .count();
        if q_left_conn != sg_left_conn {
            violations.push(format!(
                "terminal parity: {q_left_conn} queue_left{{connected}} vs \
                 {sg_left_conn} skill_group_call_left{{connected}}"
            ));
        }
        // Each skill_group_call_left{connected} must FOLLOW its agent_connected.
        if let (Some(conn), Some(left)) = (
            self.first_index("skill_group_agent_connected"),
            self.first_index("skill_group_call_left"),
        ) {
            if left < conn {
                violations.push(
                    "skill_group_call_left fired BEFORE skill_group_agent_connected".into(),
                );
            }
        }
        // The connected terminal carries the full group history when the
        // call was skill-group routed.
        for e in sg_left {
            if self.payload(e)["skill_groups"].as_str().is_none()
                && self.payload(e)["skill_groups"].as_array().is_none()
            {
                // absent field is allowed only for non-routed calls; with
                // skill events present it should carry the history.
                violations.push(
                    "skill_group_call_left missing skill_groups history for a skill-group call"
                        .into(),
                );
            }
        }

        if violations.is_empty() {
            return;
        }
        panic!(
            "queue* ↔ skill_group* parity violations for call {}:\n  - {}\n timeline:\n{}",
            self.call_id,
            violations.join("\n  - "),
            self.render()
        );
    }

    /// Agent role/attribution contract over the COMPLETE captured stream.
    ///
    /// The cross-node contract consumers rely on:
    ///
    /// * every `queue_agent_*` / `skill_group_agent_*` event (the queue
    ///   node's single-source families) carries `leg_role: "agent"` and the
    ///   expected `agent_id` — regardless of where the agent is registered;
    /// * every `call_*` lifecycle event that IS role-attributed
    ///   (`leg_role: "agent"`, i.e. the agent node's dialog events) names the
    ///   expected agent and, for leg-scoped events, carries a `leg_id`;
    /// * NO event may carry `leg_role: "agent"` for a different agent;
    /// * per-occurrence uniqueness: for each `(event_type, leg_id)` —
    ///   `leg_id` absent = session-scoped — at most ONE role-attributed
    ///   emission. This is the guard against the doubly-reported shapes
    ///   (ringing twins, caller-hop + callee answered, session re-claiming a
    ///   leg teardown).
    ///
    /// `require_client_ip` asserts the `client_ip` stamp on every
    /// role-attributed event (gateway lookup configured, agent registered)
    /// and on the queue/skill agent events.
    pub fn assert_agent_role_contract(&self, expected_agent: &str, require_client_ip: bool) {
        let mut violations: Vec<String> = Vec::new();

        let is_queue_agent_family = |t: &str| {
            t.starts_with("queue_agent_") || t.starts_with("skill_group_agent_")
        };

        // (event_type, leg_id-or-"session") -> occurrences of role=agent
        let mut occurrences: std::collections::HashMap<(String, String), usize> =
            std::collections::HashMap::new();

        for ev in &self.events {
            let t = self.etype(ev);
            let p = self.payload(ev);
            let role = p["leg_role"].as_str();
            let agent = p["agent_id"].as_str();
            let leg_key = p["leg_id"].as_str().unwrap_or("session").to_string();

            if is_queue_agent_family(t) {
                // Queue/skill families: agent identity only. Under the
                // final contract `leg_role`/`client_ip` belong exclusively to
                // the registration-home node's call_* events.
                if agent != Some(expected_agent) {
                    violations.push(format!(
                        "{t} must carry agent_id={expected_agent}, got {agent:?}"
                    ));
                }
                continue;
            }

            if role == Some("agent") {
                if agent != Some(expected_agent) {
                    violations.push(format!(
                        "{t} carries leg_role=agent for agent_id={agent:?}, expected {expected_agent}"
                    ));
                }
                if !p["leg_id"].is_null() && p["leg_id"].as_str().is_none() {
                    violations.push(format!("{t} leg-scoped agent event without a leg_id"));
                }
                if require_client_ip && p["client_ip"].as_str().is_none() {
                    violations.push(format!(
                        "{t} (leg_id={}) missing client_ip",
                        p["leg_id"]
                    ));
                }
                *occurrences.entry((t.to_string(), leg_key)).or_default() += 1;
            }
        }

        for ((etype, leg), count) in &occurrences {
            if *count > 1 {
                violations.push(format!(
                    "duplicate role=agent emission: {etype} leg_id={leg} x{count} \
                     (one occurrence must carry at most one agent-attributed event)"
                ));
            }
        }

        if violations.is_empty() {
            return;
        }
        panic!(
            "agent role/attribution contract violations for call {}:\n  - {}\n timeline:\n{}",
            self.call_id,
            violations.join("\n  - "),
            self.render()
        );
    }

    /// Closed-set check: every event type in this timeline must be one of
    /// `allowed` — catches unexpected events leaking into the stream AND
    /// subscription drift (an event type missing from the webhook filter
    /// silently starves assertions).
    pub fn assert_only_expected(&self, allowed: &[&str]) {        let mut unexpected: Vec<&str> = self
            .events
            .iter()
            .filter_map(|e| {
                let t = self.etype(e);
                (!t.is_empty() && !allowed.contains(&t)).then_some(t)
            })
            .collect();
        unexpected.sort_unstable();
        unexpected.dedup();
        if unexpected.is_empty() {
            return;
        }
        panic!(
            "unexpected RWI event types for call {} (not in the allowed set {:?}):\n  - {}\n timeline:\n{}",
            self.call_id,
            allowed,
            unexpected.join("\n  - "),
            self.render()
        );
    }

    fn render(&self) -> String {
        let mut out = String::new();
        for ev in &self.events {
            let p = self.payload(ev);
            out.push_str(&format!(
                "  {} {} leg_id={:?} agent_id={:?} queue_id={:?}\n",
                ev["timestamp"].as_str().unwrap_or(""),
                self.etype(ev),
                p["leg_id"].as_str(),
                p["agent_id"].as_str(),
                p["queue_id"].as_str(),
            ));
        }
        out
    }
}
