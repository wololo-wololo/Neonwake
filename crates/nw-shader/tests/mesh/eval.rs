// SPDX-License-Identifier: GPL-2.0-only

//! A SPIR-V evaluator for the emitted mesh modules: one workgroup, its
//! subgroups run one at a time in a chosen order between barriers (as the
//! interpreter's `WaveGroup` runs waves), the invocations of a subgroup in
//! lockstep over structured control flow.
//!
//! It covers the instructions the mesh emitter produces for the fixtures
//! and panics on any other, on loops and on a barrier in divergent control
//! flow. Running the subgroups in different orders makes a read of another
//! subgroup's writes without a barrier in between observable.
//!
//! It enforces the rules the emitted modules rely on, panicking when one is
//! broken: a workgroup variable without an initializer is undefined until
//! written, so reading it first fails; a barrier must order workgroup
//! memory (`AcquireRelease | WorkgroupMemory`, memory scope = execution
//! scope); `OpSetMeshOutputsEXT` is called once, by every invocation, with
//! uniform counts, before any output store; and output stores stay below
//! the declared counts (vertex outputs below the vertex count, primitive
//! outputs below the primitive count).

use std::collections::HashMap;
use std::sync::{Condvar, Mutex};

mod op {
    pub const EXT_INST: u16 = 12;
    pub const TYPE_VOID: u16 = 19;
    pub const TYPE_BOOL: u16 = 20;
    pub const TYPE_INT: u16 = 21;
    pub const TYPE_FLOAT: u16 = 22;
    pub const TYPE_VECTOR: u16 = 23;
    pub const TYPE_ARRAY: u16 = 28;
    pub const TYPE_RUNTIME_ARRAY: u16 = 29;
    pub const TYPE_STRUCT: u16 = 30;
    pub const TYPE_POINTER: u16 = 32;
    pub const TYPE_FUNCTION: u16 = 33;
    pub const CONSTANT_TRUE: u16 = 41;
    pub const CONSTANT_FALSE: u16 = 42;
    pub const CONSTANT: u16 = 43;
    pub const CONSTANT_COMPOSITE: u16 = 44;
    pub const CONSTANT_NULL: u16 = 46;
    pub const FUNCTION: u16 = 54;
    pub const FUNCTION_END: u16 = 56;
    pub const FUNCTION_CALL: u16 = 57;
    pub const VARIABLE: u16 = 59;
    pub const LOAD: u16 = 61;
    pub const STORE: u16 = 62;
    pub const ACCESS_CHAIN: u16 = 65;
    pub const DECORATE: u16 = 71;
    pub const VECTOR_SHUFFLE: u16 = 79;
    pub const COMPOSITE_CONSTRUCT: u16 = 80;
    pub const COMPOSITE_EXTRACT: u16 = 81;
    pub const COPY_OBJECT: u16 = 83;
    pub const U_CONVERT: u16 = 113;
    pub const BITCAST: u16 = 124;
    pub const I_ADD: u16 = 128;
    pub const I_SUB: u16 = 130;
    pub const I_MUL: u16 = 132;
    pub const LOGICAL_EQUAL: u16 = 164;
    pub const LOGICAL_NOT_EQUAL: u16 = 165;
    pub const LOGICAL_OR: u16 = 166;
    pub const LOGICAL_AND: u16 = 167;
    pub const LOGICAL_NOT: u16 = 168;
    pub const SELECT: u16 = 169;
    pub const I_EQUAL: u16 = 170;
    pub const I_NOT_EQUAL: u16 = 171;
    pub const U_GREATER_THAN: u16 = 172;
    pub const U_GREATER_THAN_EQUAL: u16 = 174;
    pub const U_LESS_THAN: u16 = 176;
    pub const U_LESS_THAN_EQUAL: u16 = 178;
    pub const SHIFT_RIGHT_LOGICAL: u16 = 194;
    pub const SHIFT_LEFT_LOGICAL: u16 = 196;
    pub const BITWISE_OR: u16 = 197;
    pub const BITWISE_XOR: u16 = 198;
    pub const BITWISE_AND: u16 = 199;
    pub const NOT: u16 = 200;
    pub const BIT_FIELD_INSERT: u16 = 201;
    pub const BIT_FIELD_U_EXTRACT: u16 = 203;
    pub const BIT_COUNT: u16 = 205;
    pub const CONTROL_BARRIER: u16 = 224;
    pub const MEMORY_BARRIER: u16 = 225;
    pub const ATOMIC_LOAD: u16 = 227;
    pub const ATOMIC_STORE: u16 = 228;
    pub const ATOMIC_EXCHANGE: u16 = 229;
    pub const ATOMIC_I_ADD: u16 = 234;
    pub const ATOMIC_I_SUB: u16 = 235;
    pub const ATOMIC_U_MIN: u16 = 237;
    pub const ATOMIC_U_MAX: u16 = 239;
    pub const ATOMIC_AND: u16 = 240;
    pub const ATOMIC_OR: u16 = 241;
    pub const ATOMIC_XOR: u16 = 242;
    pub const LOOP_MERGE: u16 = 246;
    pub const SELECTION_MERGE: u16 = 247;
    pub const LABEL: u16 = 248;
    pub const BRANCH: u16 = 249;
    pub const BRANCH_CONDITIONAL: u16 = 250;
    pub const RETURN: u16 = 253;
    pub const GROUP_NON_UNIFORM_BROADCAST_FIRST: u16 = 338;
    pub const GROUP_NON_UNIFORM_BALLOT: u16 = 339;
    pub const GROUP_NON_UNIFORM_SHUFFLE: u16 = 345;
    pub const SET_MESH_OUTPUTS_EXT: u16 = 5295;
}

const STORAGE_INPUT: u32 = 1;
const STORAGE_OUTPUT: u32 = 3;
const STORAGE_WORKGROUP: u32 = 4;
const STORAGE_FUNCTION: u32 = 7;
const STORAGE_PRIVATE: u32 = 6;

/// `AcquireRelease | WorkgroupMemory`.
const BARRIER_SEMANTICS: u64 = 0x8 | 0x100;

/// The per-primitive output builtins: point, line and triangle indices and
/// `CullPrimitiveEXT`.
const PRIMITIVE_BUILTINS: [u32; 4] = [5294, 5295, 5296, 5299];

#[derive(Clone, Debug)]
enum Type {
    Void,
    Bool,
    Int(u32),
    Float,
    Vector(u32, u32),
    Composite,
    Pointer(u32),
    Function,
}

#[derive(Clone, Debug)]
enum Val {
    Scalar(u64),
    Vector(Vec<u64>),
    Pointer(Pointer),
}

#[derive(Clone, Debug)]
struct Pointer {
    variable: u32,
    path: Vec<u32>,
    pointee: u32,
}

#[derive(Clone, Debug)]
struct Inst {
    op: u16,
    w: Vec<u32>,
}

struct Function {
    first: u32,
    blocks: HashMap<u32, Vec<Inst>>,
}

/// A parsed module.
pub struct Module {
    types: HashMap<u32, Type>,
    constants: HashMap<u32, Val>,
    /// The type of every constant and instruction result.
    result_types: HashMap<u32, u32>,
    /// Global variables: storage class, pointee type, initializer.
    globals: HashMap<u32, (u32, u32, Option<u32>)>,
    builtins: HashMap<u32, u32>,
    locations: HashMap<u32, u32>,
    bindings: HashMap<u32, u32>,
    functions: HashMap<u32, Function>,
    entry: u32,
}

impl Module {
    pub fn parse(words: &[u32]) -> Self {
        let mut m = Module {
            types: HashMap::new(),
            constants: HashMap::new(),
            result_types: HashMap::new(),
            globals: HashMap::new(),
            builtins: HashMap::new(),
            locations: HashMap::new(),
            bindings: HashMap::new(),
            functions: HashMap::new(),
            entry: 0,
        };
        let mut at = 5;
        let mut function: Option<(u32, Function)> = None;
        let mut block: Option<(u32, Vec<Inst>)> = None;
        while at < words.len() {
            let count = (words[at] >> 16) as usize;
            let opcode = (words[at] & 0xFFFF) as u16;
            let w = words[at + 1..at + count].to_vec();
            at += count;
            let no_result = matches!(
                opcode,
                op::STORE
                    | op::ATOMIC_STORE
                    | op::CONTROL_BARRIER
                    | op::MEMORY_BARRIER
                    | op::SELECTION_MERGE
                    | op::LOOP_MERGE
                    | op::BRANCH
                    | op::BRANCH_CONDITIONAL
                    | op::RETURN
                    | op::SET_MESH_OUTPUTS_EXT
            );
            if (op::CONSTANT_TRUE..=op::CONSTANT_NULL).contains(&opcode)
                || block.is_some() && !no_result
            {
                m.result_types.insert(w[1], w[0]);
            }
            match opcode {
                15 => m.entry = w[1],
                op::DECORATE => match w[1] {
                    11 => {
                        m.builtins.insert(w[0], w[2]);
                    }
                    30 => {
                        m.locations.insert(w[0], w[2]);
                    }
                    33 => {
                        m.bindings.insert(w[0], w[2]);
                    }
                    _ => {}
                },
                op::TYPE_VOID => {
                    m.types.insert(w[0], Type::Void);
                }
                op::TYPE_BOOL => {
                    m.types.insert(w[0], Type::Bool);
                }
                op::TYPE_INT => {
                    m.types.insert(w[0], Type::Int(w[1]));
                }
                op::TYPE_FLOAT => {
                    assert_eq!(w[1], 32);
                    m.types.insert(w[0], Type::Float);
                }
                op::TYPE_VECTOR => {
                    m.types.insert(w[0], Type::Vector(w[1], w[2]));
                }
                op::TYPE_ARRAY | op::TYPE_RUNTIME_ARRAY | op::TYPE_STRUCT => {
                    m.types.insert(w[0], Type::Composite);
                }
                op::TYPE_POINTER => {
                    m.types.insert(w[0], Type::Pointer(w[2]));
                }
                op::TYPE_FUNCTION => {
                    m.types.insert(w[0], Type::Function);
                }
                op::CONSTANT_TRUE => {
                    m.constants.insert(w[1], Val::Scalar(1));
                }
                op::CONSTANT_FALSE => {
                    m.constants.insert(w[1], Val::Scalar(0));
                }
                op::CONSTANT => {
                    let value = w[2] as u64 | w.get(3).map_or(0, |&h| (h as u64) << 32);
                    m.constants.insert(w[1], Val::Scalar(value));
                }
                op::CONSTANT_COMPOSITE => {
                    let parts = w[2..]
                        .iter()
                        .map(|c| match m.constants[c] {
                            Val::Scalar(v) => v,
                            _ => panic!("nested constant composite"),
                        })
                        .collect();
                    m.constants.insert(w[1], Val::Vector(parts));
                }
                op::CONSTANT_NULL => {
                    let value = match m.types[&w[0]] {
                        Type::Vector(_, n) => Val::Vector(vec![0; n as usize]),
                        Type::Composite => Val::Scalar(0),
                        _ => Val::Scalar(0),
                    };
                    m.constants.insert(w[1], value);
                }
                op::VARIABLE if function.is_none() => {
                    let Type::Pointer(pointee) = m.types[&w[0]] else {
                        panic!("variable without a pointer type")
                    };
                    m.globals.insert(w[1], (w[2], pointee, w.get(3).copied()));
                }
                op::FUNCTION => {
                    function = Some((
                        w[1],
                        Function {
                            first: 0,
                            blocks: HashMap::new(),
                        },
                    ))
                }
                op::LABEL => {
                    let f = &mut function.as_mut().unwrap().1;
                    if f.first == 0 {
                        f.first = w[0];
                    }
                    block = Some((w[0], Vec::new()));
                }
                op::FUNCTION_END => {
                    let (id, f) = function.take().unwrap();
                    m.functions.insert(id, f);
                }
                _ if block.is_some() => {
                    let terminator = matches!(
                        opcode,
                        op::BRANCH | op::BRANCH_CONDITIONAL | op::RETURN | 252 | 254 | 255
                    );
                    block.as_mut().unwrap().1.push(Inst { op: opcode, w });
                    if terminator {
                        let (label, insts) = block.take().unwrap();
                        function.as_mut().unwrap().1.blocks.insert(label, insts);
                    }
                }
                _ => {}
            }
        }
        m
    }

    /// The global variable decorated `BuiltIn builtin`.
    pub fn builtin_variable(&self, builtin: u32) -> Option<u32> {
        self.builtins
            .iter()
            .find(|&(id, &b)| b == builtin && self.globals.contains_key(id))
            .map(|(&id, _)| id)
    }

    pub fn location_variable(&self, location: u32) -> Option<u32> {
        self.locations
            .iter()
            .find(|&(_, &l)| l == location)
            .map(|(&id, _)| id)
    }

    pub fn binding_variable(&self, binding: u32) -> Option<u32> {
        self.bindings
            .iter()
            .find(|&(_, &b)| b == binding)
            .map(|(&id, _)| id)
    }
}

/// Shared memory, outputs and buffers (owner `None`) and each invocation's
/// private and function variables (owner its local index).
type Key = (Option<u32>, u32, Vec<u32>);

struct Schedule {
    order: Vec<u32>,
    turn: Option<u32>,
    alive: Vec<bool>,
    arrived: Vec<bool>,
}

impl Schedule {
    /// The next subgroup to run: the first in order still running that has
    /// not arrived at the current barrier, or, when all of them have, the
    /// first still running (the barrier releases).
    fn pass(&mut self) {
        let waiting = |s: &Self, sub: u32| s.alive[sub as usize] && !s.arrived[sub as usize];
        self.turn = self.order.iter().copied().find(|&sub| waiting(self, sub));
        if self.turn.is_none() {
            self.arrived.iter_mut().for_each(|a| *a = false);
            self.turn = self
                .order
                .iter()
                .copied()
                .find(|&sub| self.alive[sub as usize]);
        }
    }
}

struct Shared<'m> {
    module: &'m Module,
    wave: u32,
    waves: u32,
    memory: Mutex<HashMap<Key, u64>>,
    schedule: Mutex<Schedule>,
    cv: Condvar,
    mesh_outputs: Mutex<Vec<(u32, u32)>>,
    barriers: Mutex<u32>,
}

impl Shared<'_> {
    fn wait_turn(&self, sub: u32) {
        let mut s = self.schedule.lock().unwrap();
        while s.turn != Some(sub) {
            s = self.cv.wait(s).unwrap();
        }
    }

    fn barrier(&self, sub: u32) {
        {
            let mut s = self.schedule.lock().unwrap();
            s.arrived[sub as usize] = true;
            s.pass();
            self.cv.notify_all();
        }
        self.wait_turn(sub);
    }

    fn end(&self, sub: u32) {
        let mut s = self.schedule.lock().unwrap();
        s.alive[sub as usize] = false;
        s.arrived[sub as usize] = false;
        s.pass();
        self.cv.notify_all();
    }
}

/// What a workgroup left behind.
pub struct Run {
    memory: HashMap<Key, u64>,
    /// Each invocation's `OpSetMeshOutputsEXT` operands.
    pub mesh_outputs: Vec<(u32, u32)>,
    /// Workgroup barriers executed, per subgroup summed.
    pub barriers: u32,
}

impl Run {
    /// Word `path` of shared variable `variable`, if it was written.
    pub fn word(&self, variable: u32, path: &[u32]) -> Option<u64> {
        self.memory.get(&(None, variable, path.to_vec())).copied()
    }
}

/// Runs the entry point of `module` as one workgroup of `waves` subgroups
/// of `wave` invocations, the subgroups in `order`, with `buffers` (binding,
/// words) bound.
pub fn run(
    module: &Module,
    wave: u32,
    waves: u32,
    order: &[u32],
    buffers: &[(u32, &[u32])],
) -> Result<Run, String> {
    let mut memory = HashMap::new();
    for &(binding, words) in buffers {
        let variable = module.binding_variable(binding).ok_or("no such binding")?;
        for (i, &word) in words.iter().enumerate() {
            memory.insert((None, variable, vec![0, i as u32]), u64::from(word));
        }
    }
    let shared = Shared {
        module,
        wave,
        waves,
        memory: Mutex::new(memory),
        schedule: Mutex::new(Schedule {
            order: order.to_vec(),
            turn: Some(order[0]),
            alive: vec![true; waves as usize],
            arrived: vec![false; waves as usize],
        }),
        cv: Condvar::new(),
        mesh_outputs: Mutex::new(Vec::new()),
        barriers: Mutex::new(0),
    };
    let results: Vec<Result<(), String>> = std::thread::scope(|scope| {
        let handles: Vec<_> = (0..waves)
            .map(|sub| {
                let shared = &shared;
                scope.spawn(move || {
                    shared.wait_turn(sub);
                    let result = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
                        let mut s = Subgroup {
                            g: shared,
                            sub,
                            values: HashMap::new(),
                            outputs: None,
                        };
                        let all = if wave == 64 {
                            u64::MAX
                        } else {
                            (1 << wave) - 1
                        };
                        s.call(module.entry, all);
                    }));
                    shared.end(sub);
                    result.map_err(|e| {
                        e.downcast_ref::<String>()
                            .cloned()
                            .or_else(|| e.downcast_ref::<&str>().map(|s| s.to_string()))
                            .unwrap_or_default()
                    })
                })
            })
            .collect();
        handles.into_iter().map(|h| h.join().unwrap()).collect()
    });
    for result in results {
        result?;
    }
    Ok(Run {
        memory: shared.memory.into_inner().unwrap(),
        mesh_outputs: shared.mesh_outputs.into_inner().unwrap(),
        barriers: shared.barriers.into_inner().unwrap(),
    })
}

struct Subgroup<'a, 'm> {
    g: &'a Shared<'m>,
    sub: u32,
    /// Per id, each lane's value.
    values: HashMap<u32, Vec<Option<Val>>>,
    /// The subgroup's `OpSetMeshOutputsEXT` counts, once called.
    outputs: Option<(u32, u32)>,
}

fn width_mask(module: &Module, ty: u32) -> u64 {
    match module.types[&ty] {
        Type::Int(64) => u64::MAX,
        Type::Int(w) => (1 << w) - 1,
        Type::Bool => 1,
        Type::Float => u32::MAX as u64,
        Type::Vector(e, _) => width_mask(module, e),
        ref t => panic!("no width for {t:?}"),
    }
}

fn lanes(mask: u64) -> impl Iterator<Item = u32> {
    (0..64).filter(move |l| mask >> l & 1 != 0)
}

impl Subgroup<'_, '_> {
    fn module(&self) -> &Module {
        self.g.module
    }

    fn get(&self, id: u32, lane: u32) -> Val {
        if let Some(c) = self.module().constants.get(&id) {
            return c.clone();
        }
        if let Some(&(_, pointee, _)) = self.module().globals.get(&id) {
            return Val::Pointer(Pointer {
                variable: id,
                path: Vec::new(),
                pointee,
            });
        }
        self.values
            .get(&id)
            .and_then(|v| v[lane as usize].clone())
            .unwrap_or_else(|| panic!("%{id} has no value in lane {lane}"))
    }

    fn scalar(&self, id: u32, lane: u32) -> u64 {
        match self.get(id, lane) {
            Val::Scalar(v) => v,
            v => panic!("%{id} is not a scalar: {v:?}"),
        }
    }

    fn parts(&self, id: u32, lane: u32) -> Vec<u64> {
        match self.get(id, lane) {
            Val::Scalar(v) => vec![v],
            Val::Vector(v) => v,
            Val::Pointer(_) => panic!("%{id} is a pointer"),
        }
    }

    fn pointer(&self, id: u32, lane: u32) -> Pointer {
        match self.get(id, lane) {
            Val::Pointer(p) => p,
            v => panic!("%{id} is not a pointer: {v:?}"),
        }
    }

    fn set(&mut self, id: u32, lane: u32, value: Val) {
        let wave = self.g.wave as usize;
        self.values.entry(id).or_insert_with(|| vec![None; wave])[lane as usize] = Some(value);
    }

    fn local(&self, lane: u32) -> u32 {
        self.sub * self.g.wave + lane
    }

    fn key(&self, p: &Pointer, lane: u32, extra: Option<u32>) -> Key {
        let class = self
            .module()
            .globals
            .get(&p.variable)
            .map_or(STORAGE_FUNCTION, |g| g.0);
        let owner = matches!(class, STORAGE_PRIVATE | STORAGE_FUNCTION).then(|| self.local(lane));
        let mut path = p.path.clone();
        path.extend(extra);
        (owner, p.variable, path)
    }

    fn read(&self, p: &Pointer, lane: u32, extra: Option<u32>) -> u64 {
        let module = self.module();
        if let Some(&(STORAGE_INPUT, _, _)) = module.globals.get(&p.variable) {
            return self.builtin(module.builtins[&p.variable], lane, extra.unwrap_or(0));
        }
        let key = self.key(p, lane, extra);
        if let Some(&v) = self.g.memory.lock().unwrap().get(&key) {
            return v;
        }
        // Unwritten: the initializer, if a scalar one, else 0. A workgroup
        // variable without one is undefined.
        let global = module.globals.get(&p.variable);
        if let Some(&(STORAGE_WORKGROUP, _, None)) = global {
            panic!(
                "%{} {:?} is read before any write (uninitialised workgroup memory)",
                p.variable, key.2
            );
        }
        global
            .and_then(|g| g.2)
            .and_then(|init| match module.constants.get(&init) {
                Some(Val::Scalar(v)) if p.path.is_empty() => Some(*v),
                _ => None,
            })
            .unwrap_or(0)
    }

    /// Every invocation of the subgroup.
    fn all(&self) -> u64 {
        if self.g.wave == 64 {
            u64::MAX
        } else {
            (1 << self.g.wave) - 1
        }
    }

    /// Panics on a store to output `p` before `OpSetMeshOutputsEXT` or at
    /// or above its count.
    fn check_output(&self, p: &Pointer) {
        let module = self.module();
        if !matches!(
            module.globals.get(&p.variable),
            Some(&(STORAGE_OUTPUT, _, _))
        ) {
            return;
        }
        let (vertices, primitives) = self
            .outputs
            .unwrap_or_else(|| panic!("an output store before OpSetMeshOutputsEXT"));
        let primitive = module
            .builtins
            .get(&p.variable)
            .is_some_and(|b| PRIMITIVE_BUILTINS.contains(b));
        let count = if primitive { primitives } else { vertices };
        let index = *p.path.first().expect("an arrayed output");
        assert!(
            index < count,
            "output %{} slot {index} at or above the count {count}",
            p.variable
        );
    }

    fn write(&self, p: &Pointer, lane: u32, extra: Option<u32>, value: u64) {
        let key = self.key(p, lane, extra);
        self.g.memory.lock().unwrap().insert(key, value);
    }

    fn builtin(&self, builtin: u32, lane: u32, component: u32) -> u64 {
        let g = self.g;
        let below = |n: u32| if n >= 64 { u64::MAX } else { (1u64 << n) - 1 };
        let mask = |m: u64| match component {
            0 => m & 0xFFFF_FFFF,
            1 => m >> 32,
            _ => 0,
        };
        u64::from(match builtin {
            41 => lane,
            40 => self.sub,
            38 => g.waves,
            36 => g.wave,
            26 => 0,
            24 => 1,
            29 => self.local(lane),
            27 | 28 => [self.local(lane), 0, 0][component as usize],
            4416 => return mask(1 << lane),
            4417 => return mask(!below(lane)),
            4418 => return mask(!below(lane + 1)),
            4419 => return mask(below(lane + 1)),
            4420 => return mask(below(lane)),
            b => panic!("builtin {b}"),
        })
    }

    /// Calls `function` with the lanes of `mask`.
    fn call(&mut self, function: u32, mask: u64) {
        let f = &self.g.module.functions[&function];
        let mut returned = 0;
        self.region(f, f.first, mask, None, &mut returned);
    }

    fn region(
        &mut self,
        f: &Function,
        mut label: u32,
        mut mask: u64,
        stop: Option<u32>,
        returned: &mut u64,
    ) {
        'blocks: loop {
            if Some(label) == stop || mask == 0 {
                return;
            }
            let mut merge = None;
            for inst in &f.blocks[&label] {
                match inst.op {
                    op::SELECTION_MERGE => merge = Some(inst.w[0]),
                    op::LOOP_MERGE => panic!("loops are not evaluated"),
                    op::BRANCH => {
                        label = inst.w[0];
                        continue 'blocks;
                    }
                    op::BRANCH_CONDITIONAL => {
                        let merge = merge.expect("a selection merge");
                        let (mut taken, mut other) = (0, 0);
                        for l in lanes(mask) {
                            if self.scalar(inst.w[0], l) != 0 {
                                taken |= 1 << l;
                            } else {
                                other |= 1 << l;
                            }
                        }
                        for (target, m) in [(inst.w[1], taken), (inst.w[2], other)] {
                            if target != merge {
                                self.region(f, target, m, Some(merge), returned);
                            }
                        }
                        mask &= !*returned;
                        label = merge;
                        continue 'blocks;
                    }
                    op::RETURN => {
                        *returned |= mask;
                        return;
                    }
                    252 | 254 | 255 => panic!("terminator {}", inst.op),
                    _ => self.exec(inst, mask),
                }
            }
            panic!("block %{label} has no terminator");
        }
    }

    fn exec(&mut self, inst: &Inst, mask: u64) {
        let w = &inst.w;
        let module = self.g.module;
        match inst.op {
            op::FUNCTION_CALL => {
                assert_eq!(w.len(), 3, "calls without arguments only");
                self.call(w[2], mask);
                return;
            }
            op::CONTROL_BARRIER => {
                let first = mask.trailing_zeros();
                let scope = self.scalar(w[0], first);
                assert_eq!(
                    self.scalar(w[1], first),
                    scope,
                    "a barrier's memory scope is not its execution scope"
                );
                assert_eq!(
                    self.scalar(w[2], first) & BARRIER_SEMANTICS,
                    BARRIER_SEMANTICS,
                    "a barrier without AcquireRelease | WorkgroupMemory"
                );
                // A subgroup's invocations run in lockstep: only a
                // workgroup barrier (execution scope 2) synchronizes.
                if scope != 2 {
                    return;
                }
                let wave = self.g.wave;
                let all = if wave == 64 {
                    u64::MAX
                } else {
                    (1 << wave) - 1
                };
                assert_eq!(mask, all, "a barrier in divergent control flow");
                *self.g.barriers.lock().unwrap() += 1;
                self.g.barrier(self.sub);
                return;
            }
            op::MEMORY_BARRIER => return,
            op::SET_MESH_OUTPUTS_EXT => {
                assert_eq!(
                    mask,
                    self.all(),
                    "OpSetMeshOutputsEXT in divergent control flow"
                );
                assert!(self.outputs.is_none(), "a second OpSetMeshOutputsEXT");
                let first = mask.trailing_zeros();
                let counts = (
                    self.scalar(w[0], first) as u32,
                    self.scalar(w[1], first) as u32,
                );
                let mut outputs = self.g.mesh_outputs.lock().unwrap();
                for l in lanes(mask) {
                    let lane = (self.scalar(w[0], l) as u32, self.scalar(w[1], l) as u32);
                    assert_eq!(lane, counts, "non-uniform OpSetMeshOutputsEXT counts");
                    outputs.push(lane);
                }
                self.outputs = Some(counts);
                return;
            }
            op::STORE | op::ATOMIC_STORE => {
                let value_id = if inst.op == op::STORE { w[1] } else { w[3] };
                for l in lanes(mask) {
                    let p = self.pointer(w[0], l);
                    self.check_output(&p);
                    match self.get(value_id, l) {
                        Val::Scalar(v) => self.write(&p, l, None, v),
                        Val::Vector(v) => {
                            for (i, c) in v.into_iter().enumerate() {
                                self.write(&p, l, Some(i as u32), c);
                            }
                        }
                        Val::Pointer(_) => panic!("storing a pointer"),
                    }
                }
                return;
            }
            op::GROUP_NON_UNIFORM_BALLOT => {
                let mut ballot = 0u64;
                for l in lanes(mask) {
                    if self.scalar(w[3], l) != 0 {
                        ballot |= 1 << l;
                    }
                }
                for l in lanes(mask) {
                    let words = vec![ballot & 0xFFFF_FFFF, ballot >> 32, 0, 0];
                    self.set(w[1], l, Val::Vector(words));
                }
                return;
            }
            op::GROUP_NON_UNIFORM_SHUFFLE => {
                for l in lanes(mask) {
                    let source = self.scalar(w[4], l) as u32;
                    let value = if source < 64 && mask >> source & 1 != 0 {
                        self.get(w[3], source)
                    } else {
                        // Undefined: an inactive or missing lane.
                        Val::Scalar(0xDEAD_BEEF)
                    };
                    self.set(w[1], l, value);
                }
                return;
            }
            op::GROUP_NON_UNIFORM_BROADCAST_FIRST => {
                let first = mask.trailing_zeros();
                let value = self.get(w[3], first);
                for l in lanes(mask) {
                    self.set(w[1], l, value.clone());
                }
                return;
            }
            _ => {}
        }
        let (ty, id) = (w[0], w[1]);
        for l in lanes(mask) {
            let value = self.compute(module, inst, ty, l);
            self.set(id, l, value);
        }
    }

    fn compute(&self, module: &Module, inst: &Inst, ty: u32, l: u32) -> Val {
        let w = &inst.w;
        let m = || width_mask(module, ty);
        let s = |i: usize| self.scalar(w[i], l);
        let unary = |f: &dyn Fn(u64) -> u64| {
            let out: Vec<u64> = self
                .parts(w[2], l)
                .into_iter()
                .map(|a| f(a) & m())
                .collect();
            pack(out)
        };
        let binary = |f: &dyn Fn(u64, u64) -> u64| {
            let (a, b) = (self.parts(w[2], l), self.parts(w[3], l));
            assert_eq!(a.len(), b.len());
            pack(a.into_iter().zip(b).map(|(a, b)| f(a, b) & m()).collect())
        };
        let compare = |f: &dyn Fn(u64, u64) -> bool| {
            let (a, b) = (self.parts(w[2], l), self.parts(w[3], l));
            pack(
                a.into_iter()
                    .zip(b)
                    .map(|(a, b)| u64::from(f(a, b)))
                    .collect(),
            )
        };
        match inst.op {
            op::VARIABLE => {
                assert_eq!(w[2], STORAGE_FUNCTION);
                let Type::Pointer(pointee) = module.types[&ty] else {
                    panic!()
                };
                let p = Pointer {
                    variable: w[1],
                    path: Vec::new(),
                    pointee,
                };
                if let Some(&init) = w.get(3) {
                    let Val::Scalar(v) = module.constants[&init] else {
                        panic!("a composite initializer")
                    };
                    self.write(&p, l, None, v);
                }
                Val::Pointer(p)
            }
            op::LOAD | op::ATOMIC_LOAD => {
                let p = self.pointer(w[2], l);
                match module.types[&p.pointee] {
                    Type::Vector(_, n) => {
                        Val::Vector((0..n).map(|i| self.read(&p, l, Some(i))).collect())
                    }
                    Type::Bool | Type::Int(_) | Type::Float => Val::Scalar(self.read(&p, l, None)),
                    ref t => panic!("loading {t:?}"),
                }
            }
            op::ACCESS_CHAIN => {
                let mut p = self.pointer(w[2], l);
                for &index in &w[3..] {
                    p.path.push(self.scalar(index, l) as u32);
                }
                let Type::Pointer(pointee) = module.types[&ty] else {
                    panic!()
                };
                p.pointee = pointee;
                Val::Pointer(p)
            }
            op::ATOMIC_EXCHANGE..=op::ATOMIC_XOR => {
                let p = self.pointer(w[2], l);
                let old = self.read(&p, l, None);
                let v = s(5);
                let new = match inst.op {
                    op::ATOMIC_EXCHANGE => v,
                    op::ATOMIC_I_ADD => old.wrapping_add(v),
                    op::ATOMIC_I_SUB => old.wrapping_sub(v),
                    op::ATOMIC_U_MIN => old.min(v),
                    op::ATOMIC_U_MAX => old.max(v),
                    op::ATOMIC_AND => old & v,
                    op::ATOMIC_OR => old | v,
                    op::ATOMIC_XOR => old ^ v,
                    o => panic!("atomic opcode {o}"),
                } & m();
                self.write(&p, l, None, new);
                Val::Scalar(old)
            }
            op::COPY_OBJECT => self.get(w[2], l),
            op::COMPOSITE_CONSTRUCT => {
                pack(w[2..].iter().flat_map(|&c| self.parts(c, l)).collect())
            }
            op::COMPOSITE_EXTRACT => {
                assert_eq!(w.len(), 4, "one index");
                Val::Scalar(self.parts(w[2], l)[w[3] as usize])
            }
            op::VECTOR_SHUFFLE => {
                let mut all = self.parts(w[2], l);
                all.extend(self.parts(w[3], l));
                pack(w[4..].iter().map(|&i| all[i as usize]).collect())
            }
            op::BITCAST => {
                let parts = self.parts(w[2], l);
                let n = match module.types[&ty] {
                    Type::Vector(_, n) => n as usize,
                    _ => 1,
                };
                let from = width_mask(module, module.result_types[&w[2]]).count_ones();
                let total: Vec<u64> = if parts.len() == n {
                    parts
                } else if n == 2 && parts.len() == 1 && from == 64 {
                    vec![parts[0] & 0xFFFF_FFFF, parts[0] >> 32]
                } else if n == 1 && parts.len() == 2 {
                    vec![parts[0] | parts[1] << 32]
                } else {
                    panic!("bitcast of {} parts to {n}", parts.len())
                };
                pack(total)
            }
            op::U_CONVERT => unary(&|a| a),
            op::I_ADD => binary(&|a, b| a.wrapping_add(b)),
            op::I_SUB => binary(&|a, b| a.wrapping_sub(b)),
            op::I_MUL => binary(&|a, b| a.wrapping_mul(b)),
            op::BITWISE_OR | op::LOGICAL_OR => binary(&|a, b| a | b),
            op::BITWISE_AND | op::LOGICAL_AND => binary(&|a, b| a & b),
            op::BITWISE_XOR | op::LOGICAL_NOT_EQUAL => binary(&|a, b| a ^ b),
            op::LOGICAL_EQUAL => binary(&|a, b| u64::from(a == b)),
            op::NOT | op::LOGICAL_NOT => unary(&|a| !a),
            op::SHIFT_LEFT_LOGICAL => binary(&|a, b| if b >= 64 { 0 } else { a << b }),
            op::SHIFT_RIGHT_LOGICAL => binary(&|a, b| if b >= 64 { 0 } else { a >> b }),
            op::I_EQUAL => compare(&|a, b| a == b),
            op::I_NOT_EQUAL => compare(&|a, b| a != b),
            op::U_GREATER_THAN => compare(&|a, b| a > b),
            op::U_GREATER_THAN_EQUAL => compare(&|a, b| a >= b),
            op::U_LESS_THAN => compare(&|a, b| a < b),
            op::U_LESS_THAN_EQUAL => compare(&|a, b| a <= b),
            op::SELECT => {
                if s(2) != 0 {
                    self.get(w[3], l)
                } else {
                    self.get(w[4], l)
                }
            }
            op::BIT_FIELD_INSERT => {
                let (base, insert, offset, count) = (s(2), s(3), s(4), s(5));
                let field = if count >= 64 {
                    u64::MAX
                } else {
                    (1 << count) - 1
                } << offset;
                Val::Scalar((base & !field | insert << offset & field) & m())
            }
            op::BIT_FIELD_U_EXTRACT => {
                let (base, offset, count) = (s(2), s(3), s(4));
                let field = if count >= 64 {
                    u64::MAX
                } else {
                    (1 << count) - 1
                };
                Val::Scalar(base >> offset & field)
            }
            op::BIT_COUNT => unary(&|a| u64::from(a.count_ones())),
            op::EXT_INST => {
                let (a, b) = (s(4), w.get(5).map(|&id| self.scalar(id, l)));
                Val::Scalar(match w[3] {
                    38 => a.min(b.unwrap()),
                    41 => a.max(b.unwrap()),
                    73 => {
                        if a == 0 {
                            m()
                        } else {
                            u64::from(a.trailing_zeros())
                        }
                    }
                    75 => {
                        if a == 0 {
                            m()
                        } else {
                            63 - u64::from(a.leading_zeros())
                        }
                    }
                    e => panic!("GLSL.std.450 {e}"),
                })
            }
            o => panic!("opcode {o}"),
        }
    }
}

fn pack(parts: Vec<u64>) -> Val {
    if parts.len() == 1 {
        Val::Scalar(parts[0])
    } else {
        Val::Vector(parts)
    }
}
