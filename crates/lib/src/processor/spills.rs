//! Promotion of reference spills into function locals.

use std::{
    collections::{HashMap, HashSet},
    mem,
};

use walrus::{
    FunctionId, GlobalId, InstrLocId, LocalFunction, LocalId, MemoryId, Module, ModuleLocals,
    ModuleTypes, ValType,
    ir::{self, BinaryOp, Instr, InstrSeqId, InstrSeqType, Value},
};

use super::{EXTERNREF, Error, functions::get_offset};

#[derive(Debug, Clone, Copy, PartialEq)]
enum StackValue {
    /// A value with no tracked constant, address provenance, or reference type.
    Unknown,
    /// A literal `i32` that can be used in address arithmetic.
    Constant(i32),
    /// An `i32` global plus a known byte offset, potentially forming a frame base.
    GlobalAddress(GlobalId, i64),
    /// An address based on an `i32` local with a known byte offset.
    Address(LocalId, i64),
    /// An address with an unknown offset, which may alias any slot with this base.
    UnknownAddress(LocalId),
    /// A reference value with its WASM type, including nullability.
    Reference(ValType),
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
struct Slot {
    memory: MemoryId,
    base: LocalId,
    offset: i64,
}

impl Slot {
    const WIDTH: u32 = 4;

    fn from_address(memory: MemoryId, offset: u64, address: StackValue) -> Option<Self> {
        let StackValue::Address(base, displacement) = address else {
            return None;
        };
        Some(Self {
            memory,
            base,
            offset: displacement.checked_add(i64::try_from(offset).ok()?)?,
        })
    }

    fn end_offset(self, width: u32) -> i64 {
        self.offset.saturating_add(i64::from(width))
    }

    fn overlaps(self, access: Self, width: u32) -> bool {
        self.memory == access.memory
            && self.base == access.base
            && self.offset < access.end_offset(width)
            && access.offset < self.end_offset(Self::WIDTH)
    }

    fn aliases(self, value: StackValue) -> bool {
        match value {
            StackValue::Address(base, offset) => {
                self.base == base && (self.offset..self.end_offset(Self::WIDTH)).contains(&offset)
            }
            StackValue::UnknownAddress(base) => self.base == base,
            _ => false,
        }
    }
}

type ActiveSlots = HashMap<Slot, Option<ValType>>;
type Instructions = Vec<(Instr, InstrLocId)>;

pub(super) struct ReferenceSpills<'a> {
    locals: &'a mut ModuleLocals,
    types: &'a mut ModuleTypes,
    signatures: &'a HashMap<FunctionId, (usize, Vec<ValType>)>,
    i32_globals: &'a HashSet<GlobalId>,
    slots: HashMap<Slot, LocalId>,
    active_slots: ActiveSlots,
    exits: HashMap<InstrSeqId, Vec<ActiveSlots>>,
    loop_entries: HashMap<InstrSeqId, ActiveSlots>,
    frames: HashMap<LocalId, i64>,
    origins: HashMap<LocalId, (GlobalId, i64)>,
    escaped_addresses: Vec<StackValue>,
    references: HashMap<LocalId, LocalId>,
    copies: HashMap<(LocalId, ValType), LocalId>,
    addresses: HashMap<LocalId, StackValue>,
    function_name: Option<String>,
}

impl ReferenceSpills<'_> {
    pub fn process(
        module: &mut Module,
        functions: impl IntoIterator<Item = FunctionId>,
    ) -> Result<(), Error> {
        let signatures = module
            .funcs
            .iter()
            .map(|function| {
                let ty = module.types.get(function.ty());
                (function.id(), (ty.params().len(), ty.results().to_vec()))
            })
            .collect();
        let i32_globals = module
            .globals
            .iter()
            .filter_map(|global| (global.ty == ValType::I32).then_some(global.id()))
            .collect();
        for function in functions {
            let function = module.funcs.get_mut(function);
            let mut spills = ReferenceSpills {
                locals: &mut module.locals,
                types: &mut module.types,
                signatures: &signatures,
                i32_globals: &i32_globals,
                slots: HashMap::new(),
                active_slots: HashMap::new(),
                exits: HashMap::new(),
                loop_entries: HashMap::new(),
                frames: HashMap::new(),
                origins: HashMap::new(),
                escaped_addresses: vec![],
                references: HashMap::new(),
                copies: HashMap::new(),
                addresses: HashMap::new(),
                function_name: function.name.clone(),
            };
            let function = function.kind.unwrap_local_mut();
            spills.sequence(function, function.entry_block(), vec![])?;
        }
        Ok(())
    }

    #[cfg_attr(not(feature = "tracing"), allow(unused_variables))]
    fn error(&self, location: InstrLocId, reason: &str, detail: &impl std::fmt::Debug) -> Error {
        let code_offset = get_offset(location);
        #[cfg(feature = "tracing")]
        tracing::debug!(
            function_name = self.function_name.as_deref(),
            code_offset,
            reason,
            ?detail,
            "unsupported externref spill"
        );
        Error::UnsupportedReferenceSpill {
            function_name: self.function_name.clone(),
            code_offset,
        }
    }

    fn merge_slots(&mut self, other: &ActiveSlots) {
        for (&slot, ty) in &mut self.active_slots {
            if other.get(&slot) != Some(ty) {
                *ty = None;
            }
        }
        for slot in other.keys() {
            self.active_slots.entry(*slot).or_insert(None);
        }
    }

    fn aliases_spill(&self, value: StackValue) -> bool {
        self.active_slots.keys().any(|slot| slot.aliases(value))
    }

    fn assign(
        &mut self,
        local: &mut LocalId,
        value: StackValue,
        location: InstrLocId,
    ) -> Result<StackValue, Error> {
        if self.frames.contains_key(local)
            && self.active_slots.keys().any(|slot| slot.base == *local)
        {
            return Err(self.error(
                location,
                "reassigning a frame base with active spills",
                local,
            ));
        }
        self.frames.remove(local);
        self.origins.remove(local);
        self.references.remove(local);
        self.addresses.remove(local);
        match value {
            StackValue::Reference(ty) if self.locals.get(*local).ty() == ValType::I32 => {
                let replacement = *self
                    .copies
                    .entry((*local, ty))
                    .or_insert_with(|| self.locals.add(ty));
                self.references.insert(*local, replacement);
                *local = replacement;
            }
            StackValue::GlobalAddress(global, displacement) => {
                self.origins.insert(*local, (global, displacement));
                let address = StackValue::Address(*local, 0);
                self.addresses.insert(*local, address);
                return Ok(address);
            }
            StackValue::Address(_, _) | StackValue::UnknownAddress(_) => {
                self.addresses.insert(*local, value);
            }
            _ => {}
        }
        Ok(value)
    }

    fn binary_value(
        &self,
        op: BinaryOp,
        left: StackValue,
        right: StackValue,
        location: InstrLocId,
    ) -> Result<StackValue, Error> {
        if matches!(left, StackValue::Reference(_)) || matches!(right, StackValue::Reference(_)) {
            return Err(self.error(
                location,
                "binary operation on a reference",
                &(op, left, right),
            ));
        }
        Ok(match (op, left, right) {
            (
                BinaryOp::I32Add,
                StackValue::GlobalAddress(base, offset),
                StackValue::Constant(value),
            )
            | (
                BinaryOp::I32Add,
                StackValue::Constant(value),
                StackValue::GlobalAddress(base, offset),
            ) => StackValue::GlobalAddress(base, offset + i64::from(value)),
            (
                BinaryOp::I32Sub,
                StackValue::GlobalAddress(base, offset),
                StackValue::Constant(value),
            ) => StackValue::GlobalAddress(base, offset - i64::from(value)),
            (BinaryOp::I32Add, StackValue::Address(base, offset), StackValue::Constant(value))
            | (BinaryOp::I32Add, StackValue::Constant(value), StackValue::Address(base, offset)) => {
                StackValue::Address(base, offset + i64::from(value))
            }
            (BinaryOp::I32Sub, StackValue::Address(base, offset), StackValue::Constant(value)) => {
                StackValue::Address(base, offset - i64::from(value))
            }
            (
                BinaryOp::I32Add | BinaryOp::I32Sub,
                StackValue::Address(base, _) | StackValue::UnknownAddress(base),
                _,
            )
            | (
                BinaryOp::I32Add,
                _,
                StackValue::Address(base, _) | StackValue::UnknownAddress(base),
            ) => StackValue::UnknownAddress(base),
            _ => StackValue::Unknown,
        })
    }

    fn call(
        &mut self,
        call: &ir::Call,
        stack: &mut Vec<StackValue>,
        location: InstrLocId,
    ) -> Result<(), Error> {
        let (params, results) = &self.signatures[&call.func];
        let start = stack.len().saturating_sub(*params);
        if let Some(address) = stack[start..]
            .iter()
            .find(|&&value| self.aliases_spill(value))
        {
            return Err(self.error(
                location,
                "passing an active spill address to a call",
                &(call.func, address),
            ));
        }
        self.escaped_addresses
            .extend(stack[start..].iter().copied().filter(|value| {
                matches!(
                    value,
                    StackValue::Address(_, _) | StackValue::UnknownAddress(_)
                )
            }));
        stack.truncate(start);
        stack.extend(results.iter().map(|&ty| match ty {
            ValType::Ref(_) => StackValue::Reference(ty),
            _ => StackValue::Unknown,
        }));
        Ok(())
    }

    fn simple_instruction(
        &mut self,
        instruction: &mut Instr,
        stack: &mut Vec<StackValue>,
        location: InstrLocId,
    ) -> Result<bool, Error> {
        match instruction {
            Instr::LocalGet(get) => {
                if let Some(replacement) = self.references.get(&get.local) {
                    get.local = *replacement;
                }
                stack.push(match self.locals.get(get.local).ty() {
                    ty @ ValType::Ref(_) => StackValue::Reference(ty),
                    ValType::I32 => self
                        .addresses
                        .get(&get.local)
                        .copied()
                        .unwrap_or(StackValue::Address(get.local, 0)),
                    _ => StackValue::Unknown,
                });
            }
            Instr::Const(constant) => stack.push(match constant.value {
                Value::I32(value) => StackValue::Constant(value),
                _ => StackValue::Unknown,
            }),
            Instr::LocalSet(set) => {
                self.assign(
                    &mut set.local,
                    stack.pop().unwrap_or(StackValue::Unknown),
                    location,
                )?;
            }
            Instr::LocalTee(tee) => {
                let value = self.assign(
                    &mut tee.local,
                    stack.last().copied().unwrap_or(StackValue::Unknown),
                    location,
                )?;
                if let Some(top) = stack.last_mut() {
                    *top = value;
                }
            }
            Instr::GlobalGet(global) => {
                stack.push(if self.i32_globals.contains(&global.global) {
                    StackValue::GlobalAddress(global.global, 0)
                } else {
                    StackValue::Unknown
                });
            }
            Instr::GlobalSet(global) => {
                if let Some(value @ StackValue::Address(base, displacement)) = stack.pop() {
                    if let Some(&(origin, adjustment)) = self.origins.get(&base) {
                        if origin == global.global && adjustment < 0 && displacement == 0 {
                            self.frames.insert(base, -adjustment);
                            #[cfg(feature = "tracing")]
                            tracing::trace!(
                                function_name = self.function_name.as_deref(),
                                code_offset = get_offset(location),
                                ?base,
                                stack_pointer = ?origin,
                                size = -adjustment,
                                "recognized shadow stack frame"
                            );
                        } else if origin != global.global {
                            self.escaped_addresses.push(value);
                        }
                    }
                }
            }
            Instr::Drop(_) => {
                stack.pop();
            }
            Instr::Binop(binary) => {
                let right = stack.pop().unwrap_or(StackValue::Unknown);
                let left = stack.pop().unwrap_or(StackValue::Unknown);
                stack.push(self.binary_value(binary.op, left, right, location)?);
            }
            Instr::Unop(unary) => {
                if let Some(value @ StackValue::Reference(_)) = stack.pop() {
                    return Err(self.error(
                        location,
                        "unary operation on a reference",
                        &(unary, value),
                    ));
                }
                stack.push(StackValue::Unknown);
            }
            Instr::Call(call) => self.call(call, stack, location)?,
            _ => return Ok(false),
        }
        Ok(true)
    }

    fn reference_slot(
        &self,
        store: &ir::Store,
        address: StackValue,
        location: InstrLocId,
    ) -> Result<Slot, Error> {
        if !matches!(store.kind, ir::StoreKind::I32 { atomic: false }) {
            return Err(self.error(
                location,
                "reference spill requires a non-atomic i32 store",
                store,
            ));
        }
        let slot =
            Slot::from_address(store.memory, store.arg.offset, address).ok_or_else(|| {
                self.error(
                    location,
                    "cannot resolve a fixed spill address",
                    &(store, address),
                )
            })?;
        let frame_size = self.frames.get(&slot.base);
        if frame_size.is_none_or(|&size| slot.offset < 0 || slot.end_offset(Slot::WIDTH) > size) {
            return Err(self.error(
                location,
                "spill is outside a recognized stack frame",
                &(slot, frame_size),
            ));
        }
        if let Some(other) = self
            .active_slots
            .keys()
            .find(|&&other| other != slot && other.overlaps(slot, Slot::WIDTH))
        {
            return Err(self.error(
                location,
                "spill overlaps another reference slot",
                &(slot, other),
            ));
        }
        if let Some(escaped) = self
            .escaped_addresses
            .iter()
            .find(|&&value| slot.aliases(value))
        {
            return Err(self.error(
                location,
                "spill address has already escaped",
                &(slot, escaped),
            ));
        }
        Ok(slot)
    }

    fn store(
        &mut self,
        store: &ir::Store,
        stack: &mut Vec<StackValue>,
        rewritten: &mut Instructions,
        location: InstrLocId,
    ) -> Result<bool, Error> {
        let value = stack.pop().unwrap_or(StackValue::Unknown);
        let address = stack.pop().unwrap_or(StackValue::Unknown);
        if let StackValue::Reference(ty) = value {
            let slot = self.reference_slot(store, address, location)?;
            let local = *self
                .slots
                .entry(slot)
                .or_insert_with(|| self.locals.add(EXTERNREF));
            self.active_slots.insert(slot, Some(ty));
            #[cfg(feature = "tracing")]
            tracing::trace!(
                function_name = self.function_name.as_deref(),
                code_offset = get_offset(location),
                ?slot,
                ?local,
                ?ty,
                "promoted reference spill to a local"
            );
            rewritten.push((Instr::LocalSet(ir::LocalSet { local }), location));
            rewritten.push((
                Instr::Const(ir::Const {
                    value: Value::I32(0),
                }),
                InstrLocId::default(),
            ));
            return Ok(true);
        }
        if matches!(
            value,
            StackValue::Address(_, _) | StackValue::UnknownAddress(_)
        ) {
            self.escaped_addresses.push(value);
        }
        if let Some(access) = Slot::from_address(store.memory, store.arg.offset, address) {
            let width = store.kind.width();
            if let Some(slot) = self.active_slots.keys().find(|slot| {
                slot.overlaps(access, width)
                    && (access.offset > slot.offset
                        || access.end_offset(width) < slot.end_offset(Slot::WIDTH))
            }) {
                return Err(self.error(
                    location,
                    "store partially overwrites a reference slot",
                    &(access, width, slot),
                ));
            }
            self.active_slots
                .retain(|slot, _| !slot.overlaps(access, width));
        } else if self.aliases_spill(address) {
            return Err(self.error(
                location,
                "store may alias a reference slot",
                &(store, address),
            ));
        }
        Ok(false)
    }

    fn load(
        &self,
        load: &ir::Load,
        stack: &mut Vec<StackValue>,
        location: InstrLocId,
    ) -> Result<Option<(LocalId, ValType)>, Error> {
        let address = stack.pop().unwrap_or(StackValue::Unknown);
        let access = Slot::from_address(load.memory, load.arg.offset, address);
        let spill = access.and_then(|access| {
            self.active_slots
                .iter()
                .find(|(slot, _)| slot.overlaps(access, load.kind.width()))
                .map(|(&slot, &ty)| (access, slot, ty))
        });
        if let Some((access, slot, ty)) = spill {
            let Some(ty) = ty else {
                return Err(self.error(location, "reference slot has an ambiguous type", &slot));
            };
            if access != slot || !matches!(load.kind, ir::LoadKind::I32 { atomic: false }) {
                return Err(self.error(
                    location,
                    "load does not match the reference slot",
                    &(access, load.kind, slot),
                ));
            }
            let local = self.slots[&slot];
            #[cfg(feature = "tracing")]
            tracing::trace!(
                function_name = self.function_name.as_deref(),
                code_offset = get_offset(location),
                ?slot,
                ?local,
                ?ty,
                "reloaded reference spill from a local"
            );
            stack.push(StackValue::Reference(ty));
            return Ok(Some((local, ty)));
        }
        if access.is_none() && self.aliases_spill(address) {
            return Err(self.error(
                location,
                "load may alias a reference slot",
                &(load, address),
            ));
        }
        stack.push(StackValue::Unknown);
        Ok(None)
    }

    fn load_slot(rewritten: &mut Instructions, local: LocalId, ty: ValType) {
        rewritten.push((Instr::Drop(ir::Drop {}), InstrLocId::default()));
        rewritten.push((
            Instr::LocalGet(ir::LocalGet { local }),
            InstrLocId::default(),
        ));
        if let ValType::Ref(reference) = ty {
            if !reference.nullable {
                rewritten.push((
                    Instr::RefAsNonNull(ir::RefAsNonNull {}),
                    InstrLocId::default(),
                ));
            }
        }
    }

    fn branch(
        &mut self,
        function: &mut LocalFunction,
        branch: &ir::IfElse,
        stack: &mut Vec<StackValue>,
        location: InstrLocId,
    ) -> Result<(), Error> {
        stack.pop();
        let references = self.references.clone();
        let addresses = self.addresses.clone();
        let incoming_slots = self.active_slots.clone();
        let consequent = self.sequence(function, branch.consequent, vec![])?;
        let consequent_references = self.references.clone();
        let consequent_addresses = self.addresses.clone();
        let consequent_slots = self.active_slots.clone();
        self.references = references;
        self.addresses = addresses;
        self.active_slots = incoming_slots;
        let alternative = self.sequence(function, branch.alternative, vec![])?;
        if self.references != consequent_references {
            return Err(self.error(
                location,
                "branches disagree on reference locals",
                &(&consequent_references, &self.references),
            ));
        }
        self.addresses
            .retain(|local, address| consequent_addresses.get(local) == Some(address));
        self.merge_slots(&consequent_slots);
        stack.extend(
            consequent
                .into_iter()
                .zip(alternative)
                .map(|(left, right)| match (left, right) {
                    (StackValue::Reference(left), StackValue::Reference(right))
                        if left == right =>
                    {
                        StackValue::Reference(left)
                    }
                    _ => StackValue::Unknown,
                }),
        );
        Ok(())
    }

    fn merge_exits(&mut self, sequence: InstrSeqId) -> Result<(), Error> {
        for exit in self.exits.remove(&sequence).unwrap_or_default() {
            if let Some(incoming) = self
                .loop_entries
                .get(&sequence)
                .filter(|&incoming| incoming != &exit)
            {
                return Err(self.error(
                    InstrLocId::default(),
                    "loop back edge changes active spill slots",
                    &(sequence, incoming, &exit),
                ));
            }
            self.merge_slots(&exit);
        }
        self.loop_entries.remove(&sequence);
        Ok(())
    }

    fn sequence(
        &mut self,
        function: &mut LocalFunction,
        sequence: InstrSeqId,
        mut stack: Vec<StackValue>,
    ) -> Result<Vec<StackValue>, Error> {
        let sequence_type = function.block(sequence).ty;
        let results = match sequence_type {
            InstrSeqType::Simple(result) => result.into_iter().collect::<Vec<_>>(),
            InstrSeqType::MultiValue(ty) => self.types.get(ty).results().to_vec(),
        };
        let instructions = mem::take(&mut function.block_mut(sequence).instrs);
        let mut rewritten = Vec::with_capacity(instructions.len());
        for (mut instruction, mut location) in instructions {
            if self.simple_instruction(&mut instruction, &mut stack, location)? {
                rewritten.push((instruction, location));
                continue;
            }
            match &mut instruction {
                Instr::Store(store) => {
                    if self.store(store, &mut stack, &mut rewritten, location)? {
                        location = InstrLocId::default();
                    }
                }
                Instr::Load(load) => {
                    let slot = self.load(load, &mut stack, location)?;
                    rewritten.push((instruction, location));
                    if let Some((local, ty)) = slot {
                        Self::load_slot(&mut rewritten, local, ty);
                    }
                    continue;
                }
                Instr::Block(block) => {
                    stack.extend(self.sequence(function, block.seq, vec![])?);
                }
                Instr::Loop(block) => {
                    let incoming = self.active_slots.clone();
                    self.loop_entries.insert(block.seq, incoming.clone());
                    stack.extend(self.sequence(function, block.seq, vec![])?);
                    self.merge_slots(&incoming);
                }
                Instr::IfElse(branch) => {
                    self.branch(function, branch, &mut stack, location)?;
                }
                Instr::BrIf(branch) => {
                    stack.pop();
                    self.exits
                        .entry(branch.block)
                        .or_default()
                        .push(self.active_slots.clone());
                }
                Instr::Br(branch) => {
                    self.exits
                        .entry(branch.block)
                        .or_default()
                        .push(self.active_slots.clone());
                    stack.clear();
                }
                Instr::BrTable(branch) => {
                    for target in branch.blocks.iter().chain([&branch.default]) {
                        self.exits
                            .entry(*target)
                            .or_default()
                            .push(self.active_slots.clone());
                    }
                    stack.clear();
                }
                Instr::Return(_) | Instr::Unreachable(_) => {
                    stack.clear();
                }
                _ => {
                    if stack
                        .iter()
                        .any(|value| matches!(value, StackValue::Reference(_)))
                    {
                        return Err(self.error(
                            location,
                            "untracked instruction with a live reference",
                            &instruction,
                        ));
                    }
                    stack.clear();
                }
            }
            rewritten.push((instruction, location));
        }
        function.block_mut(sequence).instrs = rewritten;
        self.merge_exits(sequence)?;
        let mut values = vec![StackValue::Unknown; results.len()];
        for (value, actual) in values.iter_mut().rev().zip(stack.into_iter().rev()) {
            *value = actual;
        }
        if let Some((value, expected)) = values.iter().zip(&results).find(|&(value, expected)| matches!(value, StackValue::Reference(actual) if actual != expected)) {
            return Err(self.error(
                InstrLocId::default(),
                "reference does not match the instruction sequence result type",
                &(sequence, value, expected),
            ));
        }
        Ok(values)
    }
}
