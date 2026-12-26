//! vyges-cdc CLI.
//!
//!   vyges-cdc check NETLIST --lib L.lib --sdc S.sdc [-o OUT] [--json] [--fail-on-violation]
//!
//! Reports every clock-domain crossing, flagging unsynchronized ones. Exit codes:
//! 0 clean · 1 runtime error · 2 usage · 3 unsynchronized crossing(s) found
//! (only with --fail-on-violation).

use std::process::exit;

use vyges_cdc::cdc::{self, CdcReport};
use vyges_cdc::rdc;
use vyges_cdc::structure;
use vyges_cdc::waive;
use vyges_cdc::{liberty::Lib, netlist, sdc::Sdc};

const USAGE: &str = "\
vyges loom cdc — structural clock- and reset-domain-crossing checks

usage:
  vyges loom cdc check NETLIST --lib L.lib --sdc S.sdc [--rtl [--ranges R.json]] [-o OUT] [--json]
                       [--fail-on-violation]
  vyges loom cdc rdc   NETLIST --lib L.lib           [--rtl] [-o OUT] [--json] [--fail-on-violation]
  vyges loom cdc structure NETLIST --lib L.lib [--lib MACRO.lib ...] [--sdc S.sdc] [-o OUT] [--json]
                       [--waivers FILE] [--fail-on-violation]

`check` finds CLOCK-domain crossings; `rdc` finds RESET-domain crossings — a flop
asynchronously reset by one reset feeding a flop reset by another. A single-clock design is
CDC-clean by construction and can still fail `rdc`, so they are separate reports. `rdc` needs
no SDC: reset domains are structural, traced from the Liberty ff group's clear/preset pins.

`structure` checks the netlist itself, hierarchy flattened: cells and nets that are not whole,
loops of gates, registers with a tied or missing clock, clocks used as data, clock gates tied
open or shut, logic in clock paths, and ports without a register between inside and outside.
Without --sdc the clocks are taken from the clock pins and a missing clock is not judged.

flags:
  --lib FILE            Liberty (identifies flops + clock/data/reset pins) — required
  --sdc FILE            SDC clock definitions (the domains) — required by `check`
  --rtl                 the netlist is the elaborated RTL (`vyges physical syn synthesize`): each
                        register is read by its RTL name, the net on its stored-value output, so
                        crossings name registers as the RTL does and an SDC written against the
                        RTL applies as written. A register that cannot take its name keeps its
                        instance name, with a warning. The SDC's names are read as `vyges physical
                        sdc map` reads them, by the same code: an RTL form of a register name
                        (`cnt_reg[0]`, `a/b`) by its alias, each reported (CDC-MAP-ALIAS); an
                        ambiguous alias is reported (CDC-MAP-UNKNOWN), never guessed
  --ranges FILE         with --rtl (`check`): each vector's declared range (`vyges physical syn
                        sv-ranges`); an RTL bit index in the SDC (`r[8]` of [11:8]) is read as the
                        elaborated one (`r[0]`), reported (CDC-MAP-BIT); one outside its range is
                        reported (CDC-MAP-UNKNOWN) and read as written
  -o FILE               write the report to FILE (default: stdout)
  --json                machine-readable JSON instead of text
  --fail-on-violation   exit 3 if any unsynchronized crossing is found (CI gate)
  --fail-on-multibit    exit 3 on a multi-bit crossing too. Opt-in, because a gray-coded
                        or handshake-qualified bus looks identical here — waive the ones
                        you have reviewed with --waivers
  --waivers FILE        findings the team has accepted, each with a reason (and optionally
                        an approver and an expiry). A lapsed waiver stops applying
  --as-of YYYY-MM-DD    evaluate waiver expiry as of this date instead of today, so a
                        sign-off run reproduces
  --describe            print a machine-readable JSON description of the command
  -h, --help · -V, --version
";

fn opt(args: &[String], name: &str) -> Option<String> {
    args.iter()
        .position(|a| a == name)
        .and_then(|i| args.get(i + 1).cloned())
}

/// A JSON array of quoted strings. Instance names come from a netlist, where an escaped
/// identifier can legally carry a backslash — which would otherwise end the JSON string early.
fn jlist(v: &[String]) -> String {
    v.iter()
        .map(|s| format!("\"{}\"", s.replace('\\', "\\\\").replace('"', "\\\"")))
        .collect::<Vec<_>>()
        .join(", ")
}

/// The waiver section: what was accepted, and what about the waiver file needs attention.
///
/// Printed after the findings, never instead of them. A waived finding is one someone answered,
/// and the answer is part of the report — a run whose output does not show what was waived
/// cannot be reviewed, only trusted.
fn render_waived(o: &waive::WaiveOutcome, set: &waive::WaiverSet) -> String {
    let mut s = String::new();
    if !o.waived.is_empty() {
        s.push_str(&format!("\n  {} finding(s) waived:\n", o.waived.len()));
        for w in o.waived.iter().take(50) {
            s.push_str(&format!(
                "    {}\n      reason: {} (waiver at line {})\n",
                w.what, w.reason, w.waiver_line
            ));
        }
        if o.waived.len() > 50 {
            s.push_str(&format!("    … and {} more\n", o.waived.len() - 50));
        }
    }
    if !o.lapsed.is_empty() {
        s.push_str(&format!(
            "  [warn] {} waiver(s) have LAPSED and were not applied — their findings are \
             reported above:\n",
            o.lapsed.len()
        ));
        for i in o.lapsed.iter().take(20) {
            let w = &set.waivers[*i];
            s.push_str(&format!(
                "           line {}: expired {} — {}\n",
                w.line,
                w.expires.as_deref().unwrap_or("?"),
                w.reason
            ));
        }
    }
    if !o.stale.is_empty() {
        // A waiver matching nothing is a claim about a design that no longer exists. Left
        // unreported it stays in the file forever, and the file stops being read.
        s.push_str(&format!(
            "  note: {} waiver(s) matched nothing, or not the count they state (fixed, or the design moved):\n",
            o.stale.len()
        ));
        for i in o.stale.iter().take(20) {
            s.push_str(&format!("           line {}\n", set.waivers[*i].line));
        }
    }
    if o.no_expiry > 0 {
        s.push_str(&format!(
            "  note: {} live waiver(s) carry no expiry date.\n",
            o.no_expiry
        ));
    }
    s
}

/// Waivers on the causal trail. A verdict reached by accepting findings is a different verdict
/// from one reached without any, and whatever reads the trail has to be able to tell.
fn emit_waive_events(o: &waive::WaiveOutcome, set: &waive::WaiverSet) {
    use vyges_events::{emit, Event, Severity};
    for w in &o.waived {
        emit(
            &Event::new(
                "vyges-cdc",
                Severity::Info,
                format!(
                    "waived: {} — {} (waiver line {})",
                    w.what, w.reason, w.waiver_line
                ),
            )
            .with_code("CDC-WAIVED"),
        );
    }
    for i in &o.lapsed {
        let w = &set.waivers[*i];
        emit(
            &Event::new(
                "vyges-cdc",
                Severity::Warn,
                format!(
                    "waiver at line {} expired {} and was not applied — {}",
                    w.line,
                    w.expires.as_deref().unwrap_or("?"),
                    w.reason
                ),
            )
            .with_code("CDC-WAIVER-LAPSED"),
        );
    }
    for i in &o.stale {
        emit(
            &Event::new(
                "vyges-cdc",
                Severity::Info,
                format!(
                    "waiver at line {} matched nothing — the finding is gone or the design moved",
                    set.waivers[*i].line
                ),
            )
            .with_code("CDC-WAIVER-STALE"),
        );
    }
}

/// A crossing's setup fate, in words.
fn fate_text(f: &vyges_loom::sdc_path_fate::Fate) -> String {
    use vyges_loom::sdc_path_fate::Fate;
    match f {
        Fate::ClockGroups(g) => format!("untimed: {g}"),
        Fate::FalsePath(t) => format!("untimed: {t}"),
        Fate::MaxDelay(v, t) => format!("timed: max delay {v} ({t})"),
        Fate::Multicycle(n, t) => format!("timed: multicycle {n} ({t})"),
        Fate::ClockEdges => "timed: against the clocks' edges (the SDC says nothing about it)".to_string(),
        Fate::Undecided(why) => format!("not decided: {why}"),
    }
}

/// A JSON string literal.
fn jstr(s: &str) -> String {
    let mut o = String::from("\"");
    for ch in s.chars() {
        match ch {
            '"' => o.push_str("\\\""),
            '\\' => o.push_str("\\\\"),
            c if (c as u32) < 0x20 => o.push_str(&format!("\\u{:04x}", c as u32)),
            c => o.push(c),
        }
    }
    o.push('"');
    o
}

fn render_text(r: &CdcReport) -> String {
    let mut s = String::new();
    let unsync = r.crossings.iter().filter(|c| !c.synchronized).count();
    // Lead with the census, the way `rdc` does. Without it "0 crossings" over a design whose
    // flops were never placed in a domain reads exactly like a clean result.
    s.push_str(&format!(
        "vyges-cdc — {} flop(s) ({} placed, {} unplaced), {} domain(s), \
         {} crossing(s), {} unsynchronized, {} multi-bit\n",
        r.flops_total,
        r.flop_domain.len(),
        r.unplaced.len(),
        r.domains.len(),
        r.crossings.len(),
        unsync,
        r.multibit.len()
    ));
    if !r.unplaced.is_empty() {
        s.push_str(&format!(
            "  [warn] {} flop(s) are NOT in the analysis — their clock does not trace to a\n\
             \x20        declared clock (a divided/gated clock off a flop, or an undeclared\n\
             \x20        clock port). Crossings into or out of them cannot be seen:\n",
            r.unplaced.len()
        ));
        for f in r.unplaced.iter().take(10) {
            s.push_str(&format!("           {f}\n"));
        }
        if r.unplaced.len() > 10 {
            s.push_str(&format!(
                "           … and {} more\n",
                r.unplaced.len() - 10
            ));
        }
    }
    if !r.multibit.is_empty() {
        // Placed before the crossing list on purpose: every bit of these is about to be
        // printed as OK, and the reader needs to know that before reading the OKs.
        s.push_str(&format!(
            "  [warn] {} multi-bit crossing(s): each bit is synchronized, the BUS is not —\n\
             \x20        independent synchronizers settle on different edges, so the receiver can\n\
             \x20        latch a combination that never existed at the source. Safe only if the\n\
             \x20        bus is gray-coded or handshake-qualified, which this check cannot see:\n",
            r.multibit.len()
        ));
        for m in r.multibit.iter().take(20) {
            s.push_str(&format!(
                "           {}{} [{}] → {} [{}]   {} bits, each 2-flop synced\n",
                m.bus_from,
                m.bit_span(),
                m.from_domain,
                m.bus_to,
                m.to_domain,
                m.bits.len()
            ));
        }
        if r.multibit.len() > 20 {
            s.push_str(&format!(
                "           … and {} more\n",
                r.multibit.len() - 20
            ));
        }
    }
    if !r.multi_clocked.is_empty() {
        // Not a violation: a clock mux is a normal construct, and each side of it is analysed.
        // Worth naming because "this flop is in two domains" explains crossing counts that
        // otherwise look doubled, and because whether the mux is glitch-free is a question
        // this check does not ask.
        s.push_str(&format!(
            "  note: {} flop(s) are clocked by more than one domain (a clock mux); each is \
             checked in every domain that reaches it:\n",
            r.multi_clocked.len()
        ));
        for f in r.multi_clocked.iter().take(10) {
            let doms = r
                .flop_domain
                .get(f)
                .map(|d| d.join(", "))
                .unwrap_or_default();
            s.push_str(&format!("           {f}  [{doms}]\n"));
        }
        if r.multi_clocked.len() > 10 {
            s.push_str(&format!(
                "           … and {} more\n",
                r.multi_clocked.len() - 10
            ));
        }
    }
    if r.related_skipped > 0 {
        s.push_str(&format!(
            "  note: {} pair(s) cross clocks the SDC declares related (set_clock_groups) — \
             timed, not crossed.\n",
            r.related_skipped
        ));
    }
    if r.synchronous_skipped > 0 {
        s.push_str(&format!(
            "  note: {} pair(s) cross between a clock and one generated from it (or two from one \
             clock) — synchronous, timed, not crossed.\n",
            r.synchronous_skipped
        ));
    }
    if !r.crossings.is_empty() {
        let count = |t: Option<bool>| r.crossings.iter().filter(|c| c.setup.timed() == t).count();
        let edges = r.crossings.iter().filter(|c| c.setup == vyges_loom::sdc_path_fate::Fate::ClockEdges).count();
        s.push_str(&format!(
            "  timing (setup, as the timer decides it): {} untimed, {} timed ({} of them against the \
             clocks' edges only), {} not decided\n",
            count(Some(false)),
            count(Some(true)),
            edges,
            count(None)
        ));
    }
    if r.crossings.is_empty() {
        // Which kind of nothing this is. Three of them are distinguishable and they mean very
        // different things to the person reading a passing run.
        s.push_str(if r.flops_total == 0 {
            "  nothing to check: this netlist has no sequential cells.\n"
        } else if r.flop_domain.is_empty() {
            "  nothing was checked: no flop could be placed in a declared clock domain.\n"
        } else if r.unplaced.is_empty() {
            "  no clock-domain crossings.\n"
        } else {
            "  no clock-domain crossings among the flops that were placed.\n"
        });
        return s;
    }
    for c in r.crossings.iter().take(200) {
        let tag = if c.synchronized {
            "OK   (2-flop sync)"
        } else if c.through_logic {
            "VIOL (logic on CDC path)"
        } else {
            "VIOL (no synchronizer)"
        };
        s.push_str(&format!(
            "  {} [{}] → {} [{}]   {}   {}\n",
            c.from_flop,
            c.from_domain,
            c.to_flop,
            c.to_domain,
            tag,
            fate_text(&c.setup)
        ));
    }
    s
}

fn render_rdc_text(r: &rdc::RdcReport) -> String {
    let mut s = String::new();
    let unsync = r.crossings.iter().filter(|c| !c.synchronized).count();
    s.push_str(&format!(
        "vyges-cdc (rdc) — {} flop(s) ({} async-reset, {} without), \
         {} reset domain(s), {} crossing(s), {} unsynchronized\n",
        r.seq_flops,
        r.seq_flops - r.unreset_flops,
        r.unreset_flops,
        r.domains.len(),
        r.crossings.len(),
        unsync
    ));
    if r.crossings.is_empty() {
        // Say which kind of nothing this is. A design with no async-reset flops has nothing to
        // check, and that must not read the same as a design that was checked and came back
        // clean — a real crossbar netlist made exactly that mistake possible.
        s.push_str(if r.seq_flops == r.unreset_flops {
            "  nothing to check: no flop in this netlist has an asynchronous reset.\n"
        } else {
            "  no reset-domain crossings.\n"
        });
        return s;
    }
    for c in r.crossings.iter().take(200) {
        let tag = if c.synchronized {
            "OK   (2-flop sync)"
        } else if c.through_logic {
            "VIOL (logic on RDC path)"
        } else {
            "VIOL (no synchronizer)"
        };
        s.push_str(&format!(
            "  {} [{}] → {} [{}]   {}\n",
            c.from_flop, c.from_domain, c.to_flop, c.to_domain, tag
        ));
    }
    s
}

fn render_rdc_json(r: &rdc::RdcReport) -> String {
    let mut s = String::from("{\n");
    s.push_str(&format!("  \"reset_domains\": {},\n", r.domains.len()));
    s.push_str(&format!("  \"crossings\": {},\n", r.crossings.len()));
    s.push_str(&format!("  \"flops\": {},\n", r.seq_flops));
    s.push_str(&format!("  \"unreset_flops\": {},\n", r.unreset_flops));
    s.push_str(&format!(
        "  \"unsynchronized\": {},\n",
        r.crossings.iter().filter(|c| !c.synchronized).count()
    ));
    s.push_str("  \"items\": [\n");
    for (i, c) in r.crossings.iter().enumerate() {
        let comma = if i + 1 < r.crossings.len() { "," } else { "" };
        s.push_str(&format!(
            "    {{\"from\": \"{}\", \"to\": \"{}\", \"from_domain\": \"{}\", \"to_domain\": \"{}\", \"synchronized\": {}, \"through_logic\": {}}}{}\n",
            c.from_flop, c.to_flop, c.from_domain, c.to_domain, c.synchronized, c.through_logic, comma
        ));
    }
    s.push_str("  ]\n}\n");
    s
}

/// The causal trail for a reset-domain run. Same shape as the CDC one — `RDC-<KIND>` is the
/// clustering key, the flops and their reset domains are the co-ref keys.
fn emit_rdc_events(r: &rdc::RdcReport) {
    use vyges_events::{emit, Event, Severity};
    let mut viols = 0usize;
    for c in &r.crossings {
        if c.synchronized {
            continue;
        }
        viols += 1;
        let kind = if c.through_logic { "LOGIC" } else { "UNSYNC" };
        let detail = if c.through_logic {
            "combinational logic on reset-domain-crossing path"
        } else {
            "reset-domain crossing with no synchronizer"
        };
        emit(
            &Event::new(
                "vyges-cdc",
                Severity::Warn,
                format!(
                    "{}: {} [{}] → {} [{}]",
                    detail, c.from_flop, c.from_domain, c.to_flop, c.to_domain
                ),
            )
            .with_code(format!("RDC-{kind}"))
            .with_objects(vec![
                format!("flop:{}", c.from_flop),
                format!("flop:{}", c.to_flop),
                format!("reset:{}", c.from_domain),
                format!("reset:{}", c.to_domain),
            ]),
        );
    }
    emit(
        &Event::new(
            "vyges-cdc",
            if viols > 0 {
                Severity::Warn
            } else {
                Severity::Info
            },
            format!(
                "checked {} reset domain(s): {} crossing(s), {} unsynchronized",
                r.domains.len(),
                r.crossings.len(),
                viols
            ),
        )
        .with_code("RDC-DONE"),
    );
}

fn render_json(r: &CdcReport, o: &waive::WaiveOutcome) -> String {
    let mut s = String::from("{\n");
    s.push_str(&format!("  \"domains\": {},\n", r.domains.len()));
    s.push_str(&format!("  \"flops\": {},\n", r.flops_total));
    s.push_str(&format!("  \"flops_placed\": {},\n", r.flop_domain.len()));
    s.push_str(&format!(
        "  \"related_pairs_skipped\": {},\n",
        r.related_skipped
    ));
    s.push_str(&format!("  \"synchronous_pairs_skipped\": {},\n", r.synchronous_skipped));
    // Named, not just counted: a consumer deciding whether to trust a clean run needs to know
    // *which* flops were outside it.
    s.push_str(&format!("  \"unplaced\": [{}],\n", jlist(&r.unplaced)));
    s.push_str(&format!("  \"crossings\": {},\n", r.crossings.len()));
    s.push_str(&format!(
        "  \"unsynchronized\": {},\n",
        r.crossings.iter().filter(|c| !c.synchronized).count()
    ));
    s.push_str(&format!("  \"multibit\": {},\n", r.multibit.len()));
    s.push_str(&format!(
        "  \"multi_clocked\": [{}],\n",
        jlist(&r.multi_clocked)
    ));
    s.push_str(&format!("  \"waived\": {},\n", o.waived.len()));
    s.push_str(&format!("  \"waivers_lapsed\": {},\n", o.lapsed.len()));
    s.push_str(&format!("  \"waivers_stale\": {},\n", o.stale.len()));
    s.push_str(&format!("  \"waivers_without_expiry\": {},\n", o.no_expiry));
    s.push_str("  \"multibit_items\": [\n");
    for (i, m) in r.multibit.iter().enumerate() {
        let comma = if i + 1 < r.multibit.len() { "," } else { "" };
        s.push_str(&format!(
            "    {{\"bus_from\": \"{}\", \"bus_to\": \"{}\", \"from_domain\": \"{}\", \"to_domain\": \"{}\", \"bits\": [{}]}}{}\n",
            m.bus_from,
            m.bus_to,
            m.from_domain,
            m.to_domain,
            m.bits.iter().map(|b| b.to_string()).collect::<Vec<_>>().join(", "),
            comma
        ));
    }
    s.push_str("  ],\n");
    s.push_str("  \"items\": [\n");
    for (i, c) in r.crossings.iter().enumerate() {
        let comma = if i + 1 < r.crossings.len() { "," } else { "" };
        let timed = match c.setup.timed() {
            Some(t) => t.to_string(),
            None => "null".to_string(),
        };
        s.push_str(&format!(
            "    {{\"from\": \"{}\", \"to\": \"{}\", \"from_domain\": \"{}\", \"to_domain\": \"{}\", \"synchronized\": {}, \"through_logic\": {}, \"setup_timed\": {}, \"setup\": {}}}{}\n",
            c.from_flop, c.to_flop, c.from_domain, c.to_domain, c.synchronized, c.through_logic, timed, jstr(&fate_text(&c.setup)), comma
        ));
    }
    s.push_str("  ]\n}\n");
    s
}

/// Emit the vyges-events causal trail — one event per unsynchronized crossing + a
/// completion event. Written to stderr (the default sink) so it never mixes with the
/// report (stdout / -o). `code` (CDC-<KIND>) is the clustering key; `objects` (the
/// launch/capture nets and their clock domains) are the cross-stage co-ref keys.
fn emit_cdc_events(r: &CdcReport) {
    use vyges_events::{emit, Event, Severity};
    let mut viols = 0usize;
    for c in &r.crossings {
        if c.synchronized {
            continue; // a clean 2-flop synchronizer is not a violation
        }
        viols += 1;
        let kind = if c.through_logic { "LOGIC" } else { "UNSYNC" };
        let detail = if c.through_logic {
            "combinational logic on clock-domain-crossing path"
        } else {
            "no synchronizer on clock-domain crossing"
        };
        emit(
            &Event::new(
                "vyges-cdc",
                Severity::Warn,
                format!(
                    "{}: {} [{}] -> {} [{}]",
                    detail, c.from_flop, c.from_domain, c.to_flop, c.to_domain
                ),
            )
            .with_code(format!("CDC-{kind}"))
            .with_objects(vec![
                format!("net:{}", c.from_flop),
                format!("net:{}", c.to_flop),
                format!("clock:{}", c.from_domain),
                format!("clock:{}", c.to_domain),
            ]),
        );
    }
    for m in &r.multibit {
        emit(
            &Event::new(
                "vyges-cdc",
                Severity::Warn,
                format!(
                    "multi-bit crossing: {}{} [{}] -> {} [{}] — {} bits each synchronized \
                     independently, so the bus can be captured as a value that never existed \
                     (safe only if gray-coded or handshake-qualified, which this check cannot see)",
                    m.bus_from,
                    m.bit_span(),
                    m.from_domain,
                    m.bus_to,
                    m.to_domain,
                    m.bits.len()
                ),
            )
            .with_code("CDC-MULTIBIT")
            .with_objects(vec![
                format!("instance:{}", m.bus_from),
                format!("instance:{}", m.bus_to),
                format!("clock:{}", m.from_domain),
                format!("clock:{}", m.to_domain),
            ]),
        );
    }
    // Coverage before verdict: a clean run over a partly-placed design is a weaker statement
    // than a clean run over all of it, and only this event carries the difference to whatever
    // is reading the trail.
    if !r.unplaced.is_empty() {
        emit(
            &Event::new(
                "vyges-cdc",
                Severity::Warn,
                format!(
                    "{} of {} flop(s) are outside the analysis: their clock does not trace to a \
                     declared clock (divided/gated clock off a flop, or an undeclared clock \
                     port). Crossings involving them are not visible to this check",
                    r.unplaced.len(),
                    r.flops_total
                ),
            )
            .with_code("CDC-UNPLACED")
            .with_objects(
                r.unplaced
                    .iter()
                    .take(50)
                    .map(|f| format!("instance:{f}"))
                    .collect(),
            ),
        );
    }
    emit(
        &Event::new(
            "vyges-cdc",
            if viols == 0 {
                Severity::Info
            } else {
                Severity::Warn
            },
            format!(
                "cdc check complete: {} of {} flop(s) placed in {} domain(s); {} crossing(s), \
                 {viols} unsynchronized, {} multi-bit",
                r.flop_domain.len(),
                r.flops_total,
                r.domains.len(),
                r.crossings.len(),
                r.multibit.len()
            ),
        )
        .with_code("CDC-DONE"),
    );
}

/// Add `"report_path"` to a `--json` payload so the result says where its report landed.
///
/// String surgery rather than a JSON round-trip because this crate is std-only. Inserting
/// after the opening brace keeps every existing field untouched; an empty object gets no
/// trailing comma.
fn with_report_path(json: &str, path: Option<&str>) -> String {
    let (Some(p), Some(rest)) = (path, json.trim_start().strip_prefix('{')) else {
        return json.to_string();
    };
    let esc = p.replace('\\', "\\\\").replace('"', "\\\"");
    let sep = if rest.trim_start().starts_with('}') {
        ""
    } else {
        ","
    };
    format!("{{\"report_path\": \"{esc}\"{sep}{rest}")
}

// On Linux the whole binary (Rust, C and C++) allocates through TCMalloc, as the reference does: naming
// the crate links it in place of `malloc` and `operator new`. See Cargo.toml for the pin.
// Not when this file is built into the library as `cli_main` (feature `suite`): the suite's binaries link
// it themselves.
#[cfg(all(feature = "tcmalloc", not(feature = "suite")))]
extern crate vyges_tcmalloc_lib;

pub fn main() {
    let args: Vec<String> = std::env::args().skip(1).collect();
    if args.iter().any(|a| a == "--describe") {
        // Machine-readable description of `check` for tooling that drives it.
        const DESCRIBE: &str = r#"{
  "schema": "vyges-tool-descriptor/1.1",
  "name": "cdc",
  "summary": "structural clock-domain-crossing check",
  "maturity": "structured",
  "provenance_limitations": [
      "input_hash covers the argument vector, not the content of the netlist, Liberty or SDC it names.",
      "Liberty `include` files are not enumerated."
  ],
  "invocation": {
    "args_template": ["check", "{netlist}", "--lib", "{lib}", "--sdc", "{sdc}"],
    "optional": [
      { "arg": "out", "flag": "-o" },
      { "arg": "rtl", "flag": "--rtl" },
      { "arg": "ranges", "flag": "--ranges" }
    ],
    "emits_json": true
  },
  "inputs": {
    "type": "object",
    "required": ["netlist", "lib", "sdc"],
    "properties": {
      "netlist": { "type": "string", "description": "gate-level netlist to analyze" },
      "lib": { "type": "string", "description": "Liberty file identifying flops and clock/data pins" },
      "sdc": { "type": "string", "description": "SDC file defining clock domains" },
      "out": { "type": "string", "description": "write the report to this file instead of stdout" },
      "rtl": { "type": "boolean", "description": "the netlist is the elaborated RTL: read registers by their RTL names, so an RTL SDC applies" },
      "ranges": { "type": "string", "description": "with rtl: declared vector ranges (syn sv-ranges); the SDC's RTL bit indices are read as the elaborated ones" }
    }
  },
  "artifacts": [ { "role": "cdc_report", "field": "report_path" } ],
  "assertion": {
    "id": "cdc-synchronized",
    "field": "unsynchronized",
    "pass_when": { "eq": 0 }
  }
}
"#;
        print!("{DESCRIBE}");
        return;
    }
    if args.iter().any(|a| a == "-h" || a == "--help") || args.is_empty() {
        print!("{USAGE}");
        return;
    }
    if args.iter().any(|a| a == "-V" || a == "--version") {
        println!("vyges-cdc {}", vyges_cdc::VERSION);
        return;
    }
    if args[0] == "structure" {
        return structure_main(&args);
    }
    if args[0] != "check" && args[0] != "rdc" {
        eprintln!("error: unknown command {:?}\n{USAGE}", args[0]);
        exit(2);
    }
    let reset_mode = args[0] == "rdc";
    let Some(net) = args.get(1).filter(|a| !a.starts_with('-')) else {
        eprintln!("error: `check` needs a NETLIST path\n{USAGE}");
        exit(2);
    };
    let Some(libp) = opt(&args, "--lib") else {
        eprintln!("error: needs --lib\n{USAGE}");
        exit(2);
    };
    // `rdc` takes no SDC: reset domains are structural, not declared. Accepting one and
    // ignoring it would imply it changed the answer.
    if !reset_mode && opt(&args, "--sdc").is_none() {
        eprintln!("error: `check` needs --sdc\n{USAGE}");
        exit(2);
    }

    let rtl = args.iter().any(|a| a == "--rtl");
    if opt(&args, "--ranges").is_some() && (!rtl || reset_mode) {
        eprintln!("error: --ranges is read with --rtl, by `check` (it reads the SDC's bit indices)\n{USAGE}");
        exit(2);
    }
    let nl = netlist::load(net).unwrap_or_else(|e| die(&format!("{net}: {e}")));
    let lib = Lib::load(&libp).unwrap_or_else(|e| die(&format!("{libp}: {e}")));
    // `--rtl`: the SDC is read by the RTL naming of the netlist as elaborated
    let naming = rtl.then(|| {
        let ranges = opt(&args, "--ranges")
            .map(|p| vyges_loom::sdc_rtl_map::load_ranges(&p).unwrap_or_else(|e| die(&e)))
            .unwrap_or_default();
        vyges_loom::sdc_rtl_map::RtlNaming::new(&nl, &lib, ranges)
    });
    let nl = if rtl { rtl_view(nl, &lib, net) } else { nl };

    let json = args.iter().any(|a| a == "--json");
    let waivers = match opt(&args, "--waivers") {
        Some(p) => waive::WaiverSet::load(&p).unwrap_or_else(|e| die(&e.to_string())),
        None => waive::WaiverSet::default(),
    };
    // Expiry makes the answer depend on the date, which a sign-off run cannot have. --as-of
    // pins it so a result can be reproduced later exactly as it was reported.
    let as_of = match opt(&args, "--as-of") {
        Some(d) => waive::parse_date(&d)
            .unwrap_or_else(|| die(&format!("--as-of must be YYYY-MM-DD, got {d:?}"))),
        None => waive::today(),
    };
    let (text, unsync, multibit) = if reset_mode {
        let mut report = rdc::analyze(&nl, &lib).unwrap_or_else(|e| die(&e));
        let outcome = waive::apply_rdc(&mut report, &waivers, as_of);
        emit_rdc_events(&report);
        emit_waive_events(&outcome, &waivers);
        let n = report.crossings.iter().filter(|c| !c.synchronized).count();
        let t = if json {
            with_report_path(&render_rdc_json(&report), opt(&args, "-o").as_deref())
        } else {
            format!(
                "{}{}",
                render_rdc_text(&report),
                render_waived(&outcome, &waivers)
            )
        };
        (t, n, 0usize)
    } else {
        let sdcp = opt(&args, "--sdc").expect("checked above");
        let sdc = match naming {
            Some(naming) => load_rtl_sdc(&sdcp, &nl, &lib, naming),
            None => Sdc::load(&sdcp).unwrap_or_else(|e| die(&format!("{sdcp}: {e}"))),
        };
        let mut report = cdc::analyze(&nl, &lib, &sdc).unwrap_or_else(|e| die(&e));
        let outcome = waive::apply(&mut report, &waivers, as_of);
        emit_cdc_events(&report);
        emit_waive_events(&outcome, &waivers);
        let n = report.crossings.iter().filter(|c| !c.synchronized).count();
        let t = if json {
            with_report_path(&render_json(&report, &outcome), opt(&args, "-o").as_deref())
        } else {
            format!(
                "{}{}",
                render_text(&report),
                render_waived(&outcome, &waivers)
            )
        };
        (t, n, report.multibit.len())
    };
    match opt(&args, "-o") {
        Some(p) => {
            if let Err(e) = std::fs::write(&p, &text) {
                die(&format!("{p}: {e}"));
            }
            eprintln!("wrote {p}");
            // `-o` writes the report; the machine payload still goes to stdout, so asking
            // for the file does not cost the caller the parsed result.
            if json {
                print!("{text}");
            }
        }
        None => print!("{text}"),
    }
    let flagged = |f: &str| args.iter().any(|a| a == f);
    // Two gates, not one. A multi-bit crossing is a real finding but not a proven defect —
    // a gray-coded or handshake-qualified bus is structurally identical, and there is no
    // waiver mechanism yet to silence one — so folding it into --fail-on-violation would
    // break a correct design's build with no way out. Opt in instead.
    if (flagged("--fail-on-violation") && unsync > 0)
        || (flagged("--fail-on-multibit") && multibit > 0)
    {
        exit(3);
    }
}

fn render_structure_text(r: &structure::StructureReport) -> String {
    let c = &r.census;
    let mut s = format!(
        "vyges-cdc (structure) — {} cell(s), {} net(s), {} register(s) ({} behind a clock gate), {} clock gate(s), {} clock(s), {} finding(s)\n",
        c.cells, c.nets, c.registers, c.gated_registers, c.clock_gates, c.clocks.len(), r.findings.len()
    );
    s.push_str(&format!("  recorded: largest fan-out {} ({}), longest chain {} cell(s)\n", c.max_fanout, c.max_fanout_net, c.depth));
    s.push_str(&format!("  clocks{}: {}\n", if c.clocks_declared { "" } else { " (no --sdc: taken from the clock pins, NO-CLOCK not judged)" }, c.clocks.join(", ")));
    for n in &c.clocks_not_found {
        s.push_str(&format!("  [warn] declared clock not in the netlist, nothing traced from it: {n}\n"));
    }
    if c.unknown_cells > 0 {
        s.push_str(&format!("  [warn] {} cell(s) of unknown type: the nets on them are not judged\n", c.unknown_cells));
    }
    if c.gates_unmarked > 0 {
        s.push_str(&format!("  [warn] {} clock gate(s) whose library marks no enable pin: GATE-* not judged on them\n", c.gates_unmarked));
    }
    if let Some(n) = &c.read_notes {
        s.push_str(&format!("  [warn] reading the netlist: {n}\n"));
    }
    if !r.checked() {
        s.push_str("  nothing was checked: no cell of this netlist is in the library.\n");
    } else if r.findings.is_empty() {
        s.push_str("  no findings.\n");
    }
    for code in structure::Code::ALL {
        let of: Vec<_> = r.findings.iter().filter(|f| f.code == code).collect();
        if of.is_empty() {
            continue;
        }
        s.push_str(&format!("  {} ({}): {}\n", code.name(), of.len(), code.meaning()));
        for f in of.iter().take(50) {
            s.push_str(&format!("    {}   {}\n", f.object, f.detail));
        }
        if of.len() > 50 {
            s.push_str(&format!("    … and {} more (all of them with --json)\n", of.len() - 50));
        }
    }
    s
}

fn render_structure_json(r: &structure::StructureReport, o: &waive::WaiveOutcome) -> String {
    let c = &r.census;
    let mut s = String::from("{\n");
    s.push_str(&format!("  \"checked\": {},\n  \"findings\": {},\n", r.checked(), r.findings.len()));
    for (k, v) in [
        ("cells", c.cells), ("unknown_cells", c.unknown_cells), ("nets", c.nets), ("registers", c.registers),
        ("gated_registers", c.gated_registers), ("clock_gates", c.clock_gates), ("clock_gates_not_judged", c.gates_unmarked),
        ("max_fanout", c.max_fanout), ("longest_chain", c.depth), ("waived", o.waived.len()),
        ("waivers_lapsed", o.lapsed.len()), ("waivers_stale", o.stale.len()),
    ] {
        s.push_str(&format!("  \"{k}\": {v},\n"));
    }
    s.push_str(&format!("  \"clocks_declared\": {},\n  \"clocks\": [{}],\n  \"clocks_not_found\": [{}],\n", c.clocks_declared, jlist(&c.clocks), jlist(&c.clocks_not_found)));
    s.push_str(&format!("  \"read_notes\": {},\n  \"items\": [\n", c.read_notes.as_deref().map_or("null".to_string(), jstr)));
    for (i, f) in r.findings.iter().enumerate() {
        let comma = if i + 1 < r.findings.len() { "," } else { "" };
        s.push_str(&format!("    {{\"check\": \"{}\", \"object\": {}, \"cell\": {}, \"detail\": {}}}{comma}\n", f.code.name(), jstr(&f.object), jstr(&f.cell), jstr(&f.detail)));
    }
    s.push_str("  ]\n}\n");
    s
}

/// `structure`: the netlist's own checks. Exit 3 with --fail-on-violation on any finding, and on a
/// run that checked nothing.
fn structure_main(args: &[String]) {
    use vyges_events::{emit, Event, Severity};
    let Some(net) = args.get(1).filter(|a| !a.starts_with('-')) else {
        eprintln!("error: `structure` needs a NETLIST path\n{USAGE}");
        exit(2);
    };
    let libs: Vec<&String> = args.windows(2).filter(|w| w[0] == "--lib").map(|w| &w[1]).collect();
    if libs.is_empty() {
        eprintln!("error: needs --lib\n{USAGE}");
        exit(2);
    }
    let mut lib = Lib::default();
    for p in libs {
        lib.merge(Lib::load(p).unwrap_or_else(|e| die(&format!("{p}: {e}"))));
    }
    let opts = netlist::FlattenOptions { library_cells: Some(lib.cells.keys().cloned().collect()), ..Default::default() };
    let (nl, flat) = netlist::load_flat(net, &opts).unwrap_or_else(|e| die(&format!("{net}: {e}")));
    let sdc = opt(args, "--sdc").map(|p| Sdc::load(&p).unwrap_or_else(|e| die(&format!("{p}: {e}"))));
    let waivers = match opt(args, "--waivers") {
        Some(p) => waive::WaiverSet::load(&p).unwrap_or_else(|e| die(&e.to_string())),
        None => waive::WaiverSet::default(),
    };
    let as_of = match opt(args, "--as-of") {
        Some(d) => waive::parse_date(&d).unwrap_or_else(|| die(&format!("--as-of must be YYYY-MM-DD, got {d:?}"))),
        None => waive::today(),
    };
    let mut r = structure::analyze(&nl, &flat, &lib, sdc.as_ref()).unwrap_or_else(|e| die(&e));
    let outcome = waive::apply_structure(&mut r, &waivers, as_of);
    for f in &r.findings {
        emit(
            &Event::new("vyges-cdc", Severity::Warn, format!("{}: {} ({})", f.code.meaning(), f.object, f.detail))
                .with_code(format!("NET-{}", f.code.name()))
                .with_objects(vec![format!("object:{}", f.object)]),
        );
    }
    emit_waive_events(&outcome, &waivers);
    let ok = r.checked() && r.findings.is_empty();
    emit(
        &Event::new("vyges-cdc", if ok { Severity::Info } else { Severity::Warn },
            format!("structure check complete: {} cell(s), {} register(s), {} finding(s)", r.census.cells, r.census.registers, r.findings.len()))
        .with_code("NET-DONE"),
    );
    let json = args.iter().any(|a| a == "--json");
    let out = opt(args, "-o");
    let text = if json {
        with_report_path(&render_structure_json(&r, &outcome), out.as_deref())
    } else {
        format!("{}{}", render_structure_text(&r), render_waived(&outcome, &waivers))
    };
    if let Some(p) = &out {
        std::fs::write(p, &text).unwrap_or_else(|e| die(&format!("{p}: {e}")));
        eprintln!("wrote {p}");
    }
    if json || out.is_none() {
        print!("{text}");
    }
    if !ok && args.iter().any(|a| a == "--fail-on-violation") {
        exit(3);
    }
}

/// `--rtl`: the SDC read against the RTL view, each object pattern by the RTL naming (loom
/// `sdc_rtl_map::RtlNaming`, the reading `vyges physical sdc map` uses), and each name it read
/// differently from how it is written reported as `map` reports it (`read_notes`).
fn load_rtl_sdc(path: &str, nl: &netlist::Netlist, lib: &Lib, naming: vyges_loom::sdc_rtl_map::RtlNaming) -> Sdc {
    use vyges_events::{emit, Event, Severity};
    let mut d = vyges_loom::sdc::SdcDesign::from_netlist(nl, Some(lib));
    d.rtl = Some(naming);
    let sdc = Sdc::load_with(path, &d).unwrap_or_else(|e| die(&format!("{path}: {e}")));
    let log = d.rtl.as_ref().map(|r| r.log.borrow().clone()).unwrap_or_default();
    for n in vyges_loom::sdc_rtl_map::read_notes(&log) {
        let sev = if n.warn { Severity::Warn } else { Severity::Info };
        emit(&Event::new("vyges-cdc", sev, format!("{path}: {}", n.message)).with_code(format!("CDC-MAP-{}", n.kind)));
    }
    sdc
}

/// `--rtl`: the elaborated netlist read by RTL register names: each register instance renamed to
/// the net on its stored-value output, where a front end that keeps RTL names puts the register
/// name (loom `sdc_rtl_map::rtl_view`). Crossings then name registers as the RTL does, and an SDC
/// written against the RTL (clock groups, exceptions on registers) applies as written. A register
/// that cannot take its name keeps its instance name, with a warning saying why.
fn rtl_view(nl: netlist::Netlist, lib: &Lib, path: &str) -> netlist::Netlist {
    use vyges_events::{emit, Event, Severity};
    let v = vyges_loom::sdc_rtl_map::rtl_view(&nl, lib);
    for (inst, why) in &v.kept {
        emit(
            &Event::new("vyges-cdc", Severity::Warn, format!("{path}: register {inst} keeps its instance name: {why}"))
                .with_code("CDC-RTL-VIEW"),
        );
    }
    emit(
        &Event::new(
            "vyges-cdc",
            Severity::Info,
            format!("{path}: RTL view: {} register(s) named by their RTL name, {} kept their instance name", v.renamed, v.kept.len()),
        )
        .with_code("CDC-RTL-VIEW"),
    );
    v.netlist
}

fn die(msg: &str) -> ! {
    eprintln!("error: {msg}");
    exit(1);
}
