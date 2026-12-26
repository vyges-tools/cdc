//! The structural netlist checks: one planted fault per code, each found by its own code and no
//! other, and a design that uses clocks the right way and gives no finding at all.

use vyges_cdc::liberty::Lib;
use vyges_cdc::netlist::{self, FlattenOptions};
use vyges_cdc::sdc::Sdc;
use vyges_cdc::structure::{analyze, Code, StructureReport};
use vyges_cdc::waive::{apply_structure, parse_date, WaiverSet};

const LIB: &str = r#"library(t) {
  cell (dff) {
    ff (IQ, IQN) { clocked_on : "CLK"; next_state : "D"; clear : "!RN"; }
    pin (CLK) { direction : input; clock : true; }
    pin (D) { direction : input; timing () { related_pin : "CLK"; timing_type : setup_rising; } }
    pin (RN) { direction : input; }
    pin (Q) { direction : output; function : "IQ"; timing () { related_pin : "CLK"; timing_type : rising_edge; } }
  }
  cell (icg) {
    clock_gating_integrated_cell : "latch_posedge_precontrol";
    pin (CK) { direction : input; clock : true; clock_gate_clock_pin : true; }
    pin (E) { direction : input; clock_gate_enable_pin : true; }
    pin (TE) { direction : input; clock_gate_test_pin : true; }
    pin (GCK) { direction : output; clock_gate_out_pin : true; }
  }
  cell (buf) { pin (A) { direction : input; } pin (X) { direction : output; function : "A"; } }
  cell (inv) { pin (A) { direction : input; } pin (Y) { direction : output; function : "!A"; } }
  cell (and2) { pin (A) { direction : input; } pin (B) { direction : input; } pin (X) { direction : output; function : "A&B"; } }
  cell (mux2) { pin (A) { direction : input; } pin (B) { direction : input; } pin (S) { direction : input; }
    pin (X) { direction : output; function : "(A&!S)|(B&S)"; } }
  cell (tribuf) { pin (A) { direction : input; } pin (EN) { direction : input; }
    pin (Z) { direction : output; function : "A"; three_state : "!EN"; } }
  cell (tie) { pin (HI) { direction : output; function : "1"; } pin (LO) { direction : output; function : "0"; } }
}"#;

const SDC: &str = "create_clock -name clk -period 10 [get_ports clk]\ncreate_generated_clock -name div -source [get_ports clk] -divide_by 2 [get_pins u_div/Q]\n";

/// Gated, divided and inverted clocks, a two-way net of tristate cells, a constant data input:
/// everything here is right.
const GOOD: &str = "\
 dff i0 (.CLK(clk), .D(d), .RN(rst), .Q(a));
 inv n0 (.A(a), .Y(b));
 icg g0 (.CK(clk), .E(a), .TE(te), .GCK(gck));
 buf c0 (.A(gck), .X(gb));
 dff r0 (.CLK(gb), .D(b), .RN(rst), .Q(c));
 inv n1 (.A(clk), .Y(clkn));
 dff r1 (.CLK(clkn), .D(c), .RN(rst), .Q(e));
 dff u_div (.CLK(clk), .D(dn), .RN(rst), .Q(cdiv));
 inv n2 (.A(cdiv), .Y(dn));
 dff r2 (.CLK(cdiv), .D(lo), .RN(rst), .Q(f));
 tie t0 (.LO(lo), .HI());
 tribuf z0 (.A(e), .EN(a), .Z(z));
 tribuf z1 (.A(f), .EN(b), .Z(z));
 dff o0 (.CLK(clk), .D(z), .RN(rst), .Q(q));
";

fn run_with(body: &str, sdc: Option<&str>) -> StructureReport {
    let lib = Lib::parse(LIB).unwrap();
    let text = format!("module top(clk, d, rst, te, q, x);\n input clk, d, rst, te; output q, x;\n dff ox (.CLK(clk), .D(c), .RN(rst), .Q(x_r));\n{body}endmodule\n")
        .replace("x_r", if body.contains(".X(x)") || body.contains("(x));") { "xr" } else { "x" });
    let opts = FlattenOptions { library_cells: Some(lib.cells.keys().cloned().collect()), ..Default::default() };
    let (nl, flat) = netlist::parse_flat(&text, &opts).unwrap();
    analyze(&nl, &flat, &lib, sdc.map(|s| Sdc::parse(s).unwrap()).as_ref()).unwrap()
}

fn found(body: &str) -> Vec<(Code, String)> {
    run_with(body, Some(SDC)).findings.into_iter().map(|f| (f.code, f.object)).collect()
}

/// The good design with one replacement, or one line more.
fn planted(old: &str, new: &str) -> Vec<(Code, String)> {
    assert_eq!(GOOD.matches(old).count(), 1, "{old}");
    found(&GOOD.replace(old, new))
}

fn one(got: Vec<(Code, String)>, code: Code, object: &str) {
    assert_eq!(got, vec![(code, object.to_string())]);
}

#[test]
fn a_right_design_gives_no_finding_and_says_what_was_read() {
    let r = run_with(GOOD, Some(SDC));
    assert_eq!(r.findings, vec![]);
    assert_eq!((r.census.registers, r.census.gated_registers, r.census.clock_gates), (7, 1, 1));
    assert_eq!(r.census.clocks, ["clk", "div"]);
    assert!(r.checked() && r.census.clocks_not_found.is_empty() && r.census.read_notes.is_none());
}

#[test]
fn the_netlist_is_whole() {
    one(planted(" inv n0 (.A(a), .Y(b));", " inv n0 (.A(a), .Y(b));\n ghost u9 (.A(a));"), Code::Unresolved, "ghost");
    one(planted(".D(b), .RN(rst), .Q(c)", ".D(bb), .RN(rst), .Q(c)"), Code::NoDriver, "bb");
    one(planted(" inv n0 (.A(a), .Y(b));", " inv n0 (.A(a), .Y(b));\n buf n9 (.A(f), .X(b));"), Code::MultiDriver, "b");
    one(planted(".CLK(gb), .D(b), ", ".CLK(gb), "), Code::OpenPin, "r0/D");
}

#[test]
fn a_driver_beside_tristate_cells_or_a_port_is_a_conflict() {
    one(planted(" tribuf z1 (.A(f), .EN(b), .Z(z));", " buf z1 (.A(f), .X(z));"), Code::MultiDriver, "z");
    one(planted(" inv n0 (.A(a), .Y(b));", " inv n0 (.A(a), .Y(b));\n buf n9 (.A(f), .X(d));"), Code::MultiDriver, "d");
}

#[test]
fn a_loop_of_gates_is_named_once_and_a_loop_through_a_register_is_none() {
    one(planted(" inv n0 (.A(a), .Y(b));", " and2 l0 (.A(a), .B(k), .X(b));\n buf l1 (.A(b), .X(k));"), Code::Loop, "l0");
}

#[test]
fn a_register_without_a_moving_clock() {
    one(planted(".CLK(clkn), ", ""), Code::ClockOpen, "r1/CLK");
    one(planted(".CLK(clkn)", ".CLK(1'b0)"), Code::ClockTied, "r1/CLK");
    // behind gates: the value goes through their functions
    one(planted(" inv n1 (.A(clk), .Y(clkn));", " and2 k (.A(clk), .B(lo), .X(kk));\n inv n1 (.A(kk), .Y(clkn));"), Code::ClockTied, "r1/CLK");
    // from a register nobody declared as a clock, and from a port nobody declared
    let sdc = SDC.lines().next().unwrap();
    let got: Vec<_> = run_with(GOOD, Some(sdc)).findings.into_iter().map(|f| (f.code, f.object, f.detail)).collect();
    assert_eq!(got, [(Code::NoClock, "u_div/Q".into(), "1 register(s), such as r2".into())]);
    one(planted(".CLK(clkn)", ".CLK(te)"), Code::NoClock, "port te");
}

#[test]
fn a_clock_used_as_data_is_reported_where_it_leaves() {
    one(planted(" inv n0 (.A(a), .Y(b));", " and2 n0 (.A(a), .B(clk), .X(b));"), Code::ClockAsData, "n0/B");
    one(planted(".E(a)", ".E(cdiv)"), Code::ClockAsData, "g0/E");
    // the divider's own way back is its circuit; the same net at another register is not
    one(planted(".D(z)", ".D(cdiv)"), Code::ClockAsData, "o0/D");
    one(planted(" inv n0 (.A(a), .Y(b));", " inv n0 (.A(a), .Y(b));\n buf n9 (.A(clk), .X(x));"), Code::ClockAsData, "n9/A");
}

#[test]
fn a_clock_that_goes_out() {
    let got = planted(" buf c0 (.A(gck), .X(gb));", " buf c0 (.A(gck), .X(x));\n buf c1 (.A(x), .X(gb));");
    one(got, Code::ClockToPort, "x");
    // a gate that makes a clock for outside: data, unless the clock is declared; then a clock path
    let body = format!("{GOOD} and2 y (.A(clk), .B(a), .X(x));\n");
    one(found(&body), Code::ClockAsData, "y/A");
    let sdc = format!("{SDC}create_generated_clock -name out -source [get_ports clk] -divide_by 1 [get_ports x]\n");
    let got = run_with(&body, Some(&sdc)).findings.into_iter().map(|f| (f.code, f.object)).collect();
    one(got, Code::ClockLogic, "y");
}

#[test]
fn a_clock_gate_tied_off() {
    one(planted(".E(a), .TE(te)", ".E(1'b1), .TE(te)"), Code::GateAlways, "g0");
    one(planted(".E(a), .TE(te)", ".E(a), .TE(1'b1)"), Code::GateAlways, "g0");
    one(planted(".E(a), .TE(te)", ".E(lo), .TE(lo)"), Code::GateNever, "g0");
    one(planted(".E(a), .TE(te)", ".E(a), .TE(1'b0)"), Code::GateNoTest, "g0");
    one(planted(".E(a), .TE(te)", ".TE(te)"), Code::GateOpen, "g0/E");
}

#[test]
fn logic_in_a_clock_path() {
    one(planted(" buf c0 (.A(gck), .X(gb));", " and2 c0 (.A(gck), .B(b), .X(gb));"), Code::ClockLogic, "c0");
    let r = run_with(&GOOD.replace(" buf c0 (.A(gck), .X(gb));", " mux2 c0 (.A(gck), .B(cdiv), .S(a), .X(gb));"), Some(SDC));
    assert_eq!(r.findings.len(), 1);
    assert_eq!(r.findings[0].detail, "mux2: clk on A, div on B");
}

#[test]
fn ports_without_a_register_between() {
    one(planted("dff i0 (.CLK(clk), .D(d)", " and2 y (.A(d), .B(f), .X(dd));\n dff i0 (.CLK(clk), .D(dd)"), Code::IoInLogic, "d");
    one(planted(" inv n0 (.A(a), .Y(b));", " inv n0 (.A(a), .Y(b));\n and2 y (.A(a), .B(f), .X(x));"), Code::IoOutLogic, "x");
    one(planted(" inv n0 (.A(a), .Y(b));", " inv n0 (.A(a), .Y(b));\n and2 y (.A(a), .B(te), .X(x));"), Code::IoThrough, "x");
}

#[test]
fn without_an_sdc_the_clock_pins_say_what_a_clock_is() {
    let r = run_with(GOOD, None);
    assert!(!r.census.clocks_declared);
    assert!(r.census.clocks.contains(&"clk".to_string()) && r.census.clocks.contains(&"cdiv".to_string()));
    assert_eq!(r.findings, vec![]);
    assert_eq!(run_with(&GOOD.replace(".CLK(clkn)", ".CLK(1'b0)"), None).findings[0].code, Code::ClockTied);
}

#[test]
fn a_declared_clock_that_is_not_there_is_said() {
    let r = run_with(GOOD, Some(&SDC.replace("ports clk]\ncreate_g", "ports clock]\ncreate_g")));
    assert_eq!(r.census.clocks_not_found, ["clk (clock)"]);
    assert!(r.findings.iter().any(|f| f.code == Code::NoClock));
}

#[test]
fn a_netlist_of_unknown_cells_was_not_checked() {
    let lib = Lib::parse(LIB).unwrap();
    let opts = FlattenOptions { library_cells: Some(lib.cells.keys().cloned().collect()), ..Default::default() };
    let (nl, flat) = netlist::parse_flat("module top(a, b);\n input a; output b;\n other u (.A(a), .B(b));\nendmodule\n", &opts).unwrap();
    let r = analyze(&nl, &flat, &lib, None).unwrap();
    assert!(!r.checked());
    assert_eq!(r.findings.len(), 1, "the unknown cell, and no claim about its nets: {:?}", r.findings);
}

#[test]
fn a_waiver_names_the_check_and_the_object() {
    let body = GOOD.replace(" buf c0 (.A(gck), .X(gb));", " and2 c0 (.A(gck), .B(b), .X(gb));");
    let day = parse_date("2026-12-26").unwrap();
    let apply = |text: &str| {
        let mut r = run_with(&body, Some(SDC));
        let set = WaiverSet::parse(text).unwrap();
        let o = apply_structure(&mut r, &set, day);
        (r.findings.len(), o.waived.len(), o.stale.len(), o.lapsed.len())
    };
    assert_eq!(apply("waive: structure\ncheck: CLOCK-LOGIC\nobject: c0\nreason: chosen by hand\n"), (0, 1, 0, 0));
    assert_eq!(apply("waive: structure\ncheck: CLOCK-LOGIC\nobject: c1\nreason: chosen by hand\n"), (1, 0, 1, 0));
    assert_eq!(apply("waive: structure\ncheck: LOOP\nobject: *\nreason: r\n"), (1, 0, 1, 0));
    assert_eq!(apply("waive: structure\ncheck: CLOCK-LOGIC\nobject: *\nreason: r\nexpires: 2026-12-01\n"), (1, 0, 0, 1));
    // by library cell, with the number expected
    assert_eq!(apply("waive: structure\ncheck: CLOCK-LOGIC\ncell: and2\ncount: 1\nreason: r\n"), (0, 1, 0, 0));
    assert_eq!(apply("waive: structure\ncheck: CLOCK-LOGIC\ncell: and2\ncount: 2\nreason: r\n"), (1, 0, 1, 0));
    assert_eq!(apply("waive: structure\ncheck: CLOCK-LOGIC\ncell: or2\nreason: r\n"), (1, 0, 1, 0));
    assert!(WaiverSet::parse("waive: crossing\ncount: 1\nreason: r\n").is_err());
    assert_eq!(apply("waive: any\nreason: crossings only\n"), (1, 0, 0, 0));
    assert!(WaiverSet::parse("waive: structure\nobject: c0\nreason: r\n").is_err());
    assert!(WaiverSet::parse("waive: structure\ncheck: TYPO\nobject: c0\nreason: r\n").is_err());
    assert!(WaiverSet::parse("waive: structure\ncheck: LOOP\nreason: r\n").is_err());
}
