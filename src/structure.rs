//! Structural checks of a netlist, before anything is timed or placed.
//!
//! Each finding is something a timer passes over in silence (a register whose clock is tied has
//! no path), or something found only after a clock tree is built (a clock used as data, a gate
//! nobody chose in a clock path). The question is about the netlist alone; with an SDC the
//! declared clocks are the clocks, without one the roots of all clock pins are taken for clocks
//! and [`Code::NoClock`] is not judged.
//!
//! Values are followed through combinational cells by their Liberty functions, so a clock tied
//! behind a buffer is tied. Buses are reported once, with the number of bits.

use std::collections::{BTreeMap, BTreeSet, HashMap};

use crate::liberty::{Cell, Dir, Lib};
use crate::names::{split_bit_select, split_inst_pin};
use crate::netlist::{FlattenReport, Netlist};
use crate::sdc::Sdc;
use vyges_loom::liberty_func::Func;

/// What is wrong. The order is the order of the report.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
pub enum Code {
    Unresolved,
    NoDriver,
    MultiDriver,
    OpenPin,
    Loop,
    ClockOpen,
    ClockTied,
    NoClock,
    ClockAsData,
    ClockToPort,
    GateNever,
    GateAlways,
    GateOpen,
    GateNoTest,
    ClockLogic,
    IoThrough,
    IoInLogic,
    IoOutLogic,
}

impl Code {
    pub const ALL: [Code; 18] = [
        Code::Unresolved, Code::NoDriver, Code::MultiDriver, Code::OpenPin, Code::Loop, Code::ClockOpen,
        Code::ClockTied, Code::NoClock, Code::ClockAsData, Code::ClockToPort, Code::GateNever, Code::GateAlways,
        Code::GateOpen, Code::GateNoTest, Code::ClockLogic, Code::IoThrough, Code::IoInLogic, Code::IoOutLogic,
    ];
    /// The name in reports, events and waivers.
    pub fn name(self) -> &'static str {
        match self {
            Code::Unresolved => "UNRESOLVED",
            Code::NoDriver => "NO-DRIVER",
            Code::MultiDriver => "MULTI-DRIVER",
            Code::OpenPin => "OPEN-PIN",
            Code::Loop => "LOOP",
            Code::ClockOpen => "CLOCK-OPEN",
            Code::ClockTied => "CLOCK-TIED",
            Code::NoClock => "NO-CLOCK",
            Code::ClockAsData => "CLOCK-AS-DATA",
            Code::ClockToPort => "CLOCK-TO-PORT",
            Code::GateNever => "GATE-NEVER",
            Code::GateAlways => "GATE-ALWAYS",
            Code::GateOpen => "GATE-OPEN",
            Code::GateNoTest => "GATE-NO-TEST",
            Code::ClockLogic => "CLOCK-LOGIC",
            Code::IoThrough => "IO-THROUGH",
            Code::IoInLogic => "IO-IN-LOGIC",
            Code::IoOutLogic => "IO-OUT-LOGIC",
        }
    }
    pub fn meaning(self) -> &'static str {
        match self {
            Code::Unresolved => "cell neither in the netlist nor in the library",
            Code::NoDriver => "net that is read and never driven",
            Code::MultiDriver => "net with more than one driver",
            Code::OpenPin => "input pin left unconnected",
            Code::Loop => "loop of combinational cells",
            Code::ClockOpen => "register clock pin unconnected",
            Code::ClockTied => "register clock pin held at a constant",
            Code::NoClock => "registers no declared clock reaches",
            Code::ClockAsData => "clock on a pin that is not a clock pin",
            Code::ClockToPort => "clock leaves through an output port",
            Code::GateNever => "clock gate that never opens",
            Code::GateAlways => "clock gate that is always open",
            Code::GateOpen => "clock gate with an unconnected or undriven enable",
            Code::GateNoTest => "clock gate whose test enable is held off",
            Code::ClockLogic => "logic cell in a clock path (not a buffer, inverter or clock gate)",
            Code::IoThrough => "output that depends on an input without a register between",
            Code::IoInLogic => "input with logic before the first register",
            Code::IoOutLogic => "output with logic after the last register",
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Finding {
    pub code: Code,
    /// The cell, net, pin or port: what a waiver names.
    pub object: String,
    /// The library cell of the instance named, where there is one: what a waiver can name when
    /// synthesis gives instances new names every time.
    pub cell: String,
    pub detail: String,
}

/// What was looked at, and the figures that are recorded and not judged.
#[derive(Debug, Clone, Default)]
pub struct Census {
    pub cells: usize,
    /// Cells of unknown type: their pins have no direction, so nets on them are not judged.
    pub unknown_cells: usize,
    pub nets: usize,
    pub registers: usize,
    /// Registers behind at least one clock gate.
    pub gated_registers: usize,
    pub clock_gates: usize,
    /// Clock gates whose library cell marks no enable pin: GATE-* not judged on them.
    pub gates_unmarked: usize,
    /// Clocks looked for; `false` when they are the roots of the clock pins, for want of an SDC.
    pub clocks: Vec<String>,
    pub clocks_declared: bool,
    /// Declared clocks whose source is not in the netlist: nothing could be traced from them.
    pub clocks_not_found: Vec<String>,
    pub max_fanout: usize,
    pub max_fanout_net: String,
    /// Longest chain of combinational cells, buffers and inverters included.
    pub depth: usize,
    /// What the reader left out ([`Netlist::health`]), as it says it.
    pub read_notes: Option<String>,
}

#[derive(Debug, Clone, Default)]
pub struct StructureReport {
    pub census: Census,
    pub findings: Vec<Finding>,
}

impl StructureReport {
    /// A run over no known cell found nothing because it read nothing.
    pub fn checked(&self) -> bool {
        self.census.cells > self.census.unknown_cells
    }
}

#[derive(Default, Clone)]
struct Net {
    drivers: Vec<(usize, usize)>, // (instance, connection)
    tristate: usize,
    loads: Vec<(usize, usize)>,
    input: bool,
    output: bool,
    unknown: bool, // on an inout, or on a pin whose direction is not known
    value: Option<bool>,
}

/// How a cell is treated.
struct Kind<'a> {
    cell: &'a Cell,
    clock_pins: BTreeSet<&'a str>,
    gate: bool,
    /// `(input pin, output pin)` a change passes through at once.
    arcs: Vec<(&'a str, &'a str)>,
    funcs: Vec<(&'a str, Func)>,
    plain: bool, // buffer or inverter
}

fn kind(cell: &Cell) -> Kind<'_> {
    let gate = cell.is_clock_gate();
    let ins = || cell.pins.values().filter(|p| p.direction == Dir::In);
    let mut clock_pins: BTreeSet<&str> = ins().filter(|p| p.clock || p.is_reg_clk).map(|p| p.name.as_str()).collect();
    if gate && clock_pins.is_empty() {
        clock_pins = ins().filter(|p| !p.clock_gate_enable && !p.clock_gate_test).map(|p| p.name.as_str()).collect();
    }
    let (mut arcs, mut funcs) = (Vec::new(), Vec::new());
    for o in cell.pins.values().filter(|p| matches!(p.direction, Dir::Out)) {
        if gate {
            arcs.extend(clock_pins.iter().map(|c| (*c, o.name.as_str())));
        } else if !cell.is_seq && clock_pins.is_empty() {
            match o.function.as_deref().and_then(|f| Func::parse_in(f, |n| cell.pins.contains_key(n))) {
                Some(f) => {
                    arcs.extend(ins().filter(|p| f.ports().contains(&p.name.as_str())).map(|p| (p.name.as_str(), o.name.as_str())));
                    funcs.push((o.name.as_str(), f));
                }
                None => arcs.extend(ins().map(|p| (p.name.as_str(), o.name.as_str()))),
            }
        }
    }
    Kind { cell, clock_pins, gate, arcs, funcs, plain: cell.is_buffer() || cell.is_inverter() }
}

fn eval(f: &Func, v: &dyn Fn(&str) -> Option<bool>) -> Option<bool> {
    match f {
        Func::Port(p) => v(p),
        Func::Not(a) => eval(a, v).map(|x| !x),
        Func::And(a, b) => match (eval(a, v), eval(b, v)) {
            (Some(false), _) | (_, Some(false)) => Some(false),
            (Some(true), Some(true)) => Some(true),
            _ => None,
        },
        Func::Or(a, b) => match (eval(a, v), eval(b, v)) {
            (Some(true), _) | (_, Some(true)) => Some(true),
            (Some(false), Some(false)) => Some(false),
            _ => None,
        },
        Func::Xor(a, b) => Some(eval(a, v)? ^ eval(b, v)?),
        Func::One => Some(true),
        Func::Zero => Some(false),
    }
}

struct Graph<'a> {
    nl: &'a Netlist,
    names: Vec<&'a str>,
    nets: Vec<Net>,
    /// Per instance: the net of each connection.
    pins: Vec<Vec<usize>>,
    kinds: Vec<Option<std::rc::Rc<Kind<'a>>>>,
    id: HashMap<&'a str, usize>,
}

impl<'a> Graph<'a> {
    fn new(nl: &'a Netlist, lib: &'a Lib) -> Graph<'a> {
        let mut id: HashMap<&'a str, usize> = HashMap::new();
        let mut names: Vec<&'a str> = Vec::new();
        let mut get = |n: &'a str| {
            *id.entry(n).or_insert_with(|| {
                names.push(n);
                names.len() - 1
            })
        };
        let ports: Vec<usize> = nl.inputs.iter().chain(&nl.outputs).chain(&nl.inouts).chain(&nl.undirected).map(|p| get(p)).collect();
        let mut pins: Vec<Vec<usize>> = nl.insts.iter().map(|i| i.conns.iter().map(|(_, n)| get(n)).collect()).collect();
        let alias: Vec<(usize, usize)> = nl.aliases.iter().map(|(a, b)| (get(a), get(b))).collect();
        let supply: Vec<(usize, bool)> = nl.constants.iter().map(|(n, v)| (get(n), *v)).collect();
        // two names of one net are one net
        let mut root: Vec<usize> = (0..names.len()).collect();
        fn find(r: &mut [usize], mut x: usize) -> usize {
            while r[x] != x {
                r[x] = r[r[x]];
                x = r[x];
            }
            x
        }
        for (a, b) in alias {
            let (a, b) = (find(&mut root, a), find(&mut root, b));
            root[a.max(b)] = a.min(b);
        }
        for v in id.values_mut() {
            *v = find(&mut root, *v);
        }
        let mut nets = vec![Net::default(); names.len()];
        for (k, p) in ports.iter().enumerate() {
            let n = &mut nets[find(&mut root, *p)];
            match k {
                k if k < nl.inputs.len() => n.input = true,
                k if k < nl.inputs.len() + nl.outputs.len() => n.output = true,
                _ => n.unknown = true,
            }
        }
        for (n, v) in supply {
            nets[find(&mut root, n)].value = Some(v);
        }
        let mut cache: HashMap<&'a str, Option<std::rc::Rc<Kind<'a>>>> = HashMap::new();
        let mut kinds = Vec::with_capacity(nl.insts.len());
        for (i, inst) in nl.insts.iter().enumerate() {
            let k = cache.entry(inst.cell.as_str()).or_insert_with(|| lib.cells.get(&inst.cell).map(|c| std::rc::Rc::new(kind(c)))).clone();
            for (c, (pin, _)) in inst.conns.iter().enumerate() {
                let n = find(&mut root, pins[i][c]);
                pins[i][c] = n;
                match k.as_ref().and_then(|k| k.cell.pins.get(pin)) {
                    Some(p) if p.direction == Dir::In => nets[n].loads.push((i, c)),
                    Some(p) if p.direction == Dir::Out => {
                        nets[n].drivers.push((i, c));
                        nets[n].tristate += usize::from(p.three_state().is_some());
                    }
                    _ => nets[n].unknown = true,
                }
            }
            kinds.push(k);
        }
        Graph { nl, names, nets, pins, kinds, id }
    }

    fn net(&self, inst: usize, pin: &str) -> Option<usize> {
        self.nl.insts[inst].conns.iter().position(|(p, _)| p == pin).map(|c| self.pins[inst][c])
    }
    fn tie(&self, inst: usize, pin: &str) -> Option<bool> {
        self.nl.insts[inst].ties.iter().find(|(p, _)| p == pin).map(|(_, v)| *v)
    }
    fn value(&self, inst: usize, pin: &str) -> Option<bool> {
        self.tie(inst, pin).or_else(|| self.net(inst, pin).and_then(|n| self.nets[n].value))
    }
    fn pin_name(&self, inst: usize, c: usize) -> &'a str {
        &self.nl.insts[inst].conns[c].0
    }
    fn at(&self, inst: usize, c: usize) -> String {
        format!("{}/{}", self.nl.insts[inst].name, self.pin_name(inst, c))
    }

    /// Nets a net passes its change to at once: `(cell, pin that receives it, next net)`.
    fn next<'s>(&'s self, n: usize) -> impl Iterator<Item = (usize, &'a str, usize)> + use<'s, 'a> {
        self.nets[n].loads.iter().flat_map(move |&(i, c)| {
            let pin = self.pin_name(i, c);
            let k = self.kinds[i].clone();
            let outs: Vec<&'a str> = k.iter().flat_map(|k| k.arcs.iter().filter(|(a, _)| *a == pin).map(|(_, o)| *o)).collect();
            outs.into_iter().filter_map(move |o| self.net(i, o).map(|m| (i, pin, m)))
        })
    }
    /// Nets a net takes its change from at once.
    fn previous<'s>(&'s self, n: usize) -> impl Iterator<Item = (usize, usize)> + use<'s, 'a> {
        self.nets[n].drivers.iter().flat_map(move |&(i, c)| {
            let pin = self.pin_name(i, c);
            let k = self.kinds[i].clone();
            let ins: Vec<&'a str> = k.iter().flat_map(|k| k.arcs.iter().filter(|(_, o)| *o == pin).map(|(a, _)| *a)).collect();
            ins.into_iter().filter_map(move |a| self.net(i, a).map(|m| (i, m)))
        })
    }
    fn backward(&self, from: impl Iterator<Item = usize>) -> Vec<bool> {
        let mut seen = vec![false; self.nets.len()];
        let mut todo: Vec<usize> = from.collect();
        while let Some(n) = todo.pop() {
            if !std::mem::replace(&mut seen[n], true) {
                todo.extend(self.previous(n).map(|(_, m)| m).filter(|m| !seen[*m]));
            }
        }
        seen
    }

    /// Tie cells and constants, through the functions of the cells behind them.
    fn constants(&mut self) {
        let mut todo: Vec<usize> = (0..self.nl.insts.len()).collect();
        while let Some(i) = todo.pop() {
            let Some(k) = self.kinds[i].clone() else { continue };
            for (o, f) in &k.funcs {
                let Some(n) = self.net(i, o) else { continue };
                if self.nets[n].value.is_some() || self.nets[n].drivers.len() != 1 || self.nets[n].input {
                    continue;
                }
                if let Some(v) = eval(f, &|p| self.value(i, p)) {
                    self.nets[n].value = Some(v);
                    todo.extend(self.nets[n].loads.iter().map(|(j, _)| *j));
                }
            }
        }
    }

    /// Strongly connected groups of nets, without recursion (a chain of gates may be long).
    fn loops(&self) -> Vec<Vec<usize>> {
        let n = self.nets.len();
        let (mut index, mut low, mut on) = (vec![usize::MAX; n], vec![0; n], vec![false; n]);
        let (mut stack, mut found, mut count) = (Vec::new(), Vec::new(), 0);
        for s in 0..n {
            if index[s] != usize::MAX {
                continue;
            }
            let mut call: Vec<(usize, Vec<usize>)> = Vec::new();
            let mut enter = Some(s);
            loop {
                if let Some(v) = enter.take() {
                    index[v] = count;
                    low[v] = count;
                    count += 1;
                    stack.push(v);
                    on[v] = true;
                    call.push((v, self.next(v).map(|x| x.2).collect()));
                }
                let Some((v, rest)) = call.last_mut() else { break };
                let v = *v;
                if let Some(w) = rest.pop() {
                    if index[w] == usize::MAX {
                        enter = Some(w);
                    } else if on[w] {
                        low[v] = low[v].min(index[w]);
                    }
                    continue;
                }
                call.pop();
                if let Some((u, _)) = call.last() {
                    low[*u] = low[*u].min(low[v]);
                }
                if low[v] == index[v] {
                    let mut group = Vec::new();
                    while let Some(w) = stack.pop() {
                        on[w] = false;
                        group.push(w);
                        if w == v {
                            break;
                        }
                    }
                    if group.len() > 1 || self.next(v).any(|x| x.2 == v) {
                        found.push(group);
                    }
                }
            }
        }
        found
    }

    /// Longest chain of cells from any start to each net; nets of a loop and behind one count from
    /// where the loop is left out. `skip_plain`: buffers and inverters are not counted.
    fn depths(&self, forward: bool, skip_plain: bool, seed: &[bool], in_loop: &[bool]) -> Vec<Option<usize>> {
        let n = self.nets.len();
        let step = |v: usize| -> Vec<(usize, usize)> {
            if forward { self.next(v).map(|(i, _, m)| (i, m)).collect() } else { self.previous(v).collect() }
        };
        let mut wait = vec![0usize; n];
        for v in (0..n).filter(|v| !in_loop[*v]) {
            step(v).into_iter().filter(|(_, m)| !in_loop[*m]).for_each(|(_, m)| wait[m] += 1);
        }
        let mut d: Vec<Option<usize>> = seed.iter().map(|s| s.then_some(0)).collect();
        let mut todo: Vec<usize> = (0..n).filter(|v| wait[*v] == 0 && !in_loop[*v]).collect();
        while let Some(v) = todo.pop() {
            for (i, m) in step(v).into_iter().filter(|(_, m)| !in_loop[*m]) {
                let own = usize::from(!(skip_plain && self.kinds[i].as_ref().is_some_and(|k| k.plain)));
                d[m] = d[m].max(d[v].map(|x| x + own));
                wait[m] -= 1;
                if wait[m] == 0 {
                    todo.push(m);
                }
            }
        }
        d
    }
}

/// One finding per bus: `(code, base name) -> bits, worst figure`.
#[derive(Default)]
struct Buses(BTreeMap<(Code, String), (usize, usize)>);

impl Buses {
    fn add(&mut self, code: Code, name: &str, figure: usize) {
        let e = self.0.entry((code, split_bit_select(name).0.to_string())).or_default();
        *e = (e.0 + 1, e.1.max(figure));
    }
    fn into_findings(self, out: &mut Vec<Finding>) {
        for ((code, object), (bits, worst)) in self.0 {
            let mut detail = format!("{bits} bit(s)");
            if worst > 0 {
                detail += &format!(", up to {worst} cell(s) of logic");
            }
            out.push(Finding { code, object, cell: String::new(), detail });
        }
    }
}

/// `flat`: what flattening said about cells it could not resolve.
pub fn analyze(nl: &Netlist, flat: &FlattenReport, lib: &Lib, sdc: Option<&Sdc>) -> Result<StructureReport, String> {
    if lib.cells.is_empty() {
        return Err("no cells in the Liberty".into());
    }
    let mut g = Graph::new(nl, lib);
    g.constants();
    let g = g;
    let mut out: Vec<Finding> = Vec::new();
    let mut buses = Buses::default();
    let mut add = |code: Code, object: String, detail: String| out.push(Finding { code, object, cell: String::new(), detail });
    let clocked = |i: usize| g.kinds[i].as_ref().filter(|k| !k.gate && !k.clock_pins.is_empty());

    // the netlist is whole
    for (cell, n) in &flat.undefined_cells {
        add(Code::Unresolved, cell.clone(), format!("{n} instance(s)"));
    }
    for (v, n) in g.nets.iter().enumerate() {
        let sources = n.drivers.len() + usize::from(n.input);
        let read = !n.loads.is_empty() || n.output;
        if sources == 0 && read && !n.unknown && n.value.is_none() {
            buses.add(Code::NoDriver, g.names[v], 0);
        }
        let held = nl.constants.iter().any(|(c, _)| g.id.get(c.as_str()) == Some(&v));
        if (sources > 1 && (n.tristate < n.drivers.len() || n.input)) || (held && sources > 0) {
            let mut who: Vec<String> = n.drivers.iter().take(4).map(|&(i, c)| g.at(i, c)).collect();
            who.extend(n.input.then(|| "an input port".to_string()));
            who.extend(held.then(|| "a supply declaration".to_string()));
            add(Code::MultiDriver, g.names[v].to_string(), format!("driven by {}", who.join(", ")));
        }
    }
    for (i, inst) in nl.insts.iter().enumerate() {
        let Some(k) = &g.kinds[i] else { continue };
        let positional = inst.conns.iter().any(|(p, _)| p.is_empty());
        for p in k.cell.pins.values().filter(|p| p.direction == Dir::In && !positional) {
            if g.net(i, &p.name).is_none() && g.tie(i, &p.name).is_none() {
                let gate_pin = k.gate && (p.clock_gate_enable || p.clock_gate_test);
                let code = if k.clock_pins.contains(p.name.as_str()) { Code::ClockOpen } else if gate_pin { Code::GateOpen } else { Code::OpenPin };
                add(code, format!("{}/{}", inst.name, p.name), inst.cell.clone());
            }
        }
    }
    let mut in_loop = vec![false; g.nets.len()];
    for group in g.loops() {
        let mut cells: BTreeSet<&str> = BTreeSet::new();
        for v in &group {
            in_loop[*v] = true;
            cells.extend(g.nets[*v].drivers.iter().map(|(i, _)| nl.insts[*i].name.as_str()));
        }
        let first: Vec<&str> = cells.iter().take(5).copied().collect();
        add(Code::Loop, first.first().unwrap_or(&"?").to_string(), format!("{} net(s), {} cell(s): {}{}", group.len(), cells.len(), first.join(", "), if cells.len() > 5 { ", ..." } else { "" }));
    }

    // clocks: from every clock pin back, and from every clock forward
    let clock_pin_nets: Vec<usize> = (0..nl.insts.len())
        .filter_map(|i| clocked(i).map(|k| (i, k)))
        .flat_map(|(i, k)| k.clock_pins.iter().filter_map(|p| g.net(i, p)).collect::<Vec<_>>())
        .collect();
    let mut census = Census { clocks_declared: sdc.is_some(), read_notes: nl.health(), ..Census::default() };
    let mut source: BTreeMap<usize, String> = BTreeMap::new();
    if let Some(sdc) = sdc {
        for c in sdc.clocks.iter().filter(|c| !c.is_virtual()) {
            let pin = || {
                let (inst, pin) = split_inst_pin(&c.source)?;
                g.net(nl.insts.iter().position(|i| i.name == inst)?, pin)
            };
            match g.id.get(c.source.as_str()).copied().or_else(pin) {
                Some(n) => {
                    source.insert(n, c.name.clone());
                    census.clocks.push(c.name.clone());
                }
                None => census.clocks_not_found.push(format!("{} ({})", c.name, c.source)),
            }
        }
    } else {
        // the roots of the clock pins, but not the enables that join a clock in a logic cell
        for &p in &clock_pin_nets {
            let (mut todo, mut seen) = (vec![p], BTreeSet::new());
            while let Some(v) = todo.pop() {
                if !seen.insert(v) || g.nets[v].value.is_some() {
                    continue;
                }
                let before: Vec<usize> = g.previous(v).map(|x| x.1).collect();
                if before.is_empty() && (v == p || g.nets[v].input) {
                    source.entry(v).or_insert_with(|| g.names[v].to_string());
                }
                todo.extend(before);
            }
        }
        census.clocks = source.values().cloned().collect();
    }
    // a declared clock is a clock wherever it is declared: the path to a clock output too
    let to_clock = g.backward(clock_pin_nets.iter().chain(source.keys()).copied());
    let mut clock: Vec<BTreeSet<&str>> = vec![BTreeSet::new(); g.nets.len()];
    let mut gated = vec![false; g.nets.len()];
    let mut todo: Vec<usize> = Vec::new();
    for (v, name) in &source {
        clock[*v].insert(name.as_str());
        todo.push(*v);
    }
    while let Some(v) = todo.pop() {
        for (i, _, m) in g.next(v).collect::<Vec<_>>() {
            if source.contains_key(&m) || g.nets[m].value.is_some() {
                continue;
            }
            let add: Vec<&str> = clock[v].difference(&clock[m]).copied().collect();
            let gate = (gated[v] || g.kinds[i].as_ref().is_some_and(|k| k.gate)) && !gated[m];
            if !add.is_empty() || gate {
                clock[m].extend(add);
                gated[m] |= gate;
                todo.push(m);
            }
        }
    }
    let list = |v: usize| clock[v].iter().copied().collect::<Vec<_>>().join(", ");

    let mut unclocked: BTreeMap<String, Vec<&str>> = BTreeMap::new();
    for (i, inst) in nl.insts.iter().enumerate() {
        let Some(k) = &g.kinds[i] else { continue };
        for p in &k.clock_pins {
            if let Some(v) = g.value(i, p) {
                add(Code::ClockTied, format!("{}/{p}", inst.name), format!("held at {}, {}", u8::from(v), inst.cell));
            } else if let Some(v) = g.net(i, p).filter(|v| sdc.is_some() && !k.gate && clock[*v].is_empty()) {
                // where it does come from
                let back = g.backward(std::iter::once(v));
                let mut roots: Vec<String> = (0..back.len())
                    .filter(|r| back[*r] && g.nets[*r].value.is_none() && g.previous(*r).next().is_none())
                    .map(|r| match g.nets[r].drivers.first() {
                        Some(&(j, c)) => g.at(j, c),
                        None if g.nets[r].input => format!("port {}", g.names[r]),
                        None => format!("undriven net {}", g.names[r]),
                    })
                    .collect();
                roots.sort();
                unclocked.entry(roots.join(" + ")).or_default().push(&inst.name);
            }
        }
        if clocked(i).is_some() {
            census.registers += 1;
            census.gated_registers += usize::from(k.clock_pins.iter().filter_map(|p| g.net(i, p)).any(|v| gated[v]));
        }
        if !k.gate {
            // logic in a clock path
            let ins: BTreeSet<&str> = k.arcs.iter().filter(|(a, o)| {
                g.net(i, a).is_some_and(|v| !clock[v].is_empty()) && g.net(i, o).is_some_and(|m| to_clock[m] && g.nets[m].value.is_none())
            }).map(|(a, _)| *a).collect();
            if !k.plain && !ins.is_empty() {
                let from: Vec<String> = ins.iter().filter_map(|p| g.net(i, p).map(|v| format!("{} on {p}", list(v)))).collect();
                add(Code::ClockLogic, inst.name.clone(), format!("{}: {}", inst.cell, from.join(", ")));
            }
            continue;
        }
        census.clock_gates += 1;
        let marked = |test: bool| k.cell.pins.values().filter(move |p| if test { p.clock_gate_test } else { p.clock_gate_enable });
        census.gates_unmarked += usize::from(marked(false).next().is_none());
        let level = |p: &str| g.value(i, p);
        for p in marked(false).chain(marked(true)) {
            let undriven = g.net(i, &p.name).is_some_and(|v| {
                let n = &g.nets[v];
                n.drivers.is_empty() && !n.input && !n.unknown && n.value.is_none()
            });
            if undriven {
                add(Code::GateOpen, format!("{}/{}", inst.name, p.name), "undriven net".into());
            }
        }
        let on = |p: &crate::liberty::Pin| level(&p.name) == Some(true);
        let off = |p: &crate::liberty::Pin| level(&p.name) == Some(false);
        if marked(false).any(on) || marked(true).any(on) {
            add(Code::GateAlways, inst.name.clone(), inst.cell.clone());
        } else if marked(false).next().is_some() && marked(false).all(off) && marked(true).all(off) {
            add(Code::GateNever, inst.name.clone(), inst.cell.clone());
        } else if marked(true).any(off) {
            add(Code::GateNoTest, inst.name.clone(), inst.cell.clone());
        }
    }
    for (root, regs) in unclocked {
        add(Code::NoClock, root, format!("{} register(s), such as {}", regs.len(), regs.iter().take(3).copied().collect::<Vec<_>>().join(", ")));
    }

    // nets whose change ends anywhere but at a clock pin; a cell with nothing behind it uses nothing
    let used = g.backward((0..g.nets.len()).filter(|v| {
        let n = &g.nets[*v];
        n.output || n.unknown || n.loads.iter().any(|&(i, c)| {
            let pin = g.pin_name(i, c);
            g.kinds[i].as_ref().is_some_and(|k| !k.clock_pins.contains(pin) && !k.arcs.iter().any(|(a, _)| *a == pin))
        })
    }));

    // a clock that leaves the clock network: a load that is no clock pin and leads to none
    for v in (0..g.nets.len()).filter(|v| !clock[*v].is_empty()) {
        // a net that no clock pin hangs on, and is no clock itself, was reported where it left
        if !to_clock[v] && !source.contains_key(&v) {
            continue;
        }
        if g.nets[v].output && !(census.clocks_declared && source.contains_key(&v)) {
            buses.add(Code::ClockToPort, g.names[v], 0);
        }
        for &(i, c) in &g.nets[v].loads {
            let (Some(k), pin) = (&g.kinds[i], g.pin_name(i, c)) else { continue };
            let onward = k.arcs.iter().any(|(a, o)| *a == pin && g.net(i, o).is_some_and(|m| to_clock[m] || source.contains_key(&m)));
            let mut behind = k.arcs.iter().filter(|(a, _)| *a == pin).peekable();
            let idle = behind.peek().is_some() && !behind.any(|(_, o)| g.net(i, o).is_some_and(|m| used[m]));
            if k.clock_pins.contains(pin) || onward || idle || divides_itself(&g, v, i, c) {
                continue;
            }
            add(Code::ClockAsData, g.at(i, c), format!("clock {} on {}", list(v), nl.insts[i].cell));
        }
    }

    // ports: a register between inside and outside
    let is_clock = |v: usize| !clock[v].is_empty();
    let data_end = |v: usize| {
        g.nets[v].loads.iter().any(|&(i, c)| {
            let pin = g.pin_name(i, c);
            g.kinds[i].as_ref().is_some_and(|k| {
                (k.gate || !k.clock_pins.is_empty() || k.cell.is_seq) && !k.clock_pins.contains(pin) && !k.cell.async_reset_pins.iter().any(|r| r == pin)
            })
        })
    };
    let all = |f: &dyn Fn(usize) -> bool| (0..g.nets.len()).map(f).collect::<Vec<bool>>();
    let to_out = g.depths(false, true, &all(&|v| g.nets[v].output && g.nets[v].value.is_none()), &in_loop);
    let to_reg = g.depths(false, true, &all(&data_end), &in_loop);
    let from_in = g.depths(true, true, &all(&|v| g.nets[v].input && !is_clock(v)), &in_loop);
    let from_reg = g.depths(true, true, &all(&|v| {
        g.nets[v].drivers.iter().any(|&(i, _)| g.kinds[i].as_ref().is_some_and(|k| !k.clock_pins.is_empty() || k.cell.is_seq))
    }), &in_loop);
    for p in &nl.inputs {
        let v = g.id[p.as_str()];
        if !is_clock(v) && to_out[v].is_none() && to_reg[v].is_some_and(|d| d > 0) {
            buses.add(Code::IoInLogic, p, to_reg[v].unwrap_or(0));
        }
    }
    for p in &nl.outputs {
        let v = g.id[p.as_str()];
        if is_clock(v) || g.nets[v].value.is_some() {
            continue;
        }
        if let Some(d) = from_in[v] {
            buses.add(Code::IoThrough, p, d);
        } else if let Some(d) = from_reg[v].filter(|d| *d > 0) {
            buses.add(Code::IoOutLogic, p, d);
        }
    }

    // recorded, not judged
    census.cells = nl.insts.len();
    census.unknown_cells = g.kinds.iter().filter(|k| k.is_none()).count();
    census.nets = g.nets.len();
    census.depth = g.depths(true, false, &vec![true; g.nets.len()], &in_loop).into_iter().flatten().max().unwrap_or(0);
    if let Some(v) = (0..g.nets.len()).filter(|v| !is_clock(*v) && g.nets[*v].value.is_none()).max_by_key(|v| (g.nets[*v].loads.len(), std::cmp::Reverse(*v))) {
        census.max_fanout = g.nets[v].loads.len();
        census.max_fanout_net = g.names[v].to_string();
    }
    buses.into_findings(&mut out);
    let cells: HashMap<&str, &str> = nl.insts.iter().map(|i| (i.name.as_str(), i.cell.as_str())).collect();
    for f in out.iter_mut().filter(|f| !matches!(f.code, Code::Unresolved | Code::NoDriver | Code::MultiDriver | Code::NoClock) && f.code < Code::IoThrough) {
        let inst = cells.get(f.object.as_str()).or_else(|| cells.get(split_inst_pin(&f.object)?.0));
        f.cell = inst.map(|c| c.to_string()).unwrap_or_default();
    }
    out.sort_by(|a, b| (a.code, &a.object).cmp(&(b.code, &b.object)));
    Ok(StructureReport { census, findings: out })
}

/// A register that makes a clock and reads it back to toggle: the clock's own circuit, no use of
/// it as data. True when everything behind this pin ends at that register.
fn divides_itself(g: &Graph, net: usize, inst: usize, conn: usize) -> bool {
    let own: Vec<usize> = g.nets[net].drivers.iter().map(|d| d.0).filter(|i| g.kinds[*i].as_ref().is_some_and(|k| !k.gate && !k.clock_pins.is_empty())).collect();
    if own.is_empty() {
        return false;
    }
    let (mut todo, mut seen) = (vec![(inst, conn)], BTreeSet::new());
    while let Some((i, c)) = todo.pop() {
        if own.contains(&i) || !seen.insert((i, c)) {
            continue;
        }
        let Some(k) = &g.kinds[i] else { return false };
        let pin = g.pin_name(i, c);
        let outs: Vec<usize> = k.arcs.iter().filter(|(a, _)| *a == pin).filter_map(|(_, o)| g.net(i, o)).collect();
        if outs.is_empty() || seen.len() > 64 || outs.iter().any(|m| g.nets[*m].output || g.nets[*m].loads.is_empty()) {
            return false;
        }
        todo.extend(outs.iter().flat_map(|m| g.nets[*m].loads.iter().copied()));
    }
    true
}
