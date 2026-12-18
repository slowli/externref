//! Stateful WASM module processing.

use std::{
    collections::{HashMap, HashSet},
    iter, mem,
};

use walrus::{
    ExportItem, FunctionBuilder, FunctionId, ImportKind, LocalFunction, LocalId, Module,
    ModuleLocals, ModuleTypes, TypeId, ValType, ir,
};

use super::{
    EXTERNREF, Error, Location, NON_NULL_EXTERNREF, Processor,
    functions::{ExternrefImports, PatchedFunctions, get_offset},
    spills::ReferenceSpills,
};
use crate::{Function, FunctionKind, ValueType};

#[derive(Debug)]
pub(crate) struct ProcessingState {
    patched_fns: PatchedFunctions,
    process_spills: bool,
}

impl ProcessingState {
    pub fn new(module: &mut Module, processor: &Processor<'_>) -> Result<Self, Error> {
        let imports = ExternrefImports::new(&mut module.imports)?;
        let patched_fns = PatchedFunctions::new(module, &imports, processor);
        Ok(Self {
            patched_fns,
            process_spills: processor.process_spills,
        })
    }

    #[cfg_attr(feature = "tracing", tracing::instrument(skip_all))]
    #[cfg_attr(not(feature = "tracing"), allow(unused_variables))]
    pub fn replace_functions(&self, module: &mut Module) -> Result<HashSet<FunctionId>, Error> {
        let (replaced_count, guarded_fns) = self.patched_fns.replace_calls(module)?;
        #[cfg(feature = "tracing")]
        tracing::info!(replaced_count, "replaced calls to externref imports");
        Ok(guarded_fns)
    }

    #[cfg_attr(feature = "tracing", tracing::instrument(skip_all))]
    pub fn process_functions(
        &self,
        functions: &[Function<'_>],
        guarded_fns: &HashSet<FunctionId>,
        module: &mut Module,
    ) -> Result<(), Error> {
        // First, resolve function IDs for exports / imports.
        let function_ids: Result<Vec<_>, _> = functions
            .iter()
            .map(|function| Self::function_id(function, module))
            .collect();
        let function_ids = function_ids?;

        // Determine which functions return externrefs (only patched imports or exports can
        // do that).
        let mut functions_returning_ref = self.patched_fns.ref_functions().clone();

        for (function, &fn_id) in functions.iter().zip(&function_ids) {
            if let Some(fn_id) = fn_id {
                let type_id = module.funcs.get(fn_id).ty();
                let (params, results) = module.types.params_results(type_id);
                if results.len() == 1
                    && let Some(ty) = function.types.get(params.len()).and_then(reference_type)
                {
                    functions_returning_ref.insert(fn_id, ty);
                }

                if let FunctionKind::Import(_) = function.kind {
                    transform_import(module, function, fn_id)?;
                }
            }
        }

        let functions_by_id = function_ids
            .into_iter()
            .zip(functions)
            .filter_map(|(fn_id, function)| fn_id.map(|fn_id| (fn_id, function)));
        let functions_by_id: HashMap<_, _> = functions_by_id.collect();

        let local_fn_ids: Vec<_> = module.funcs.iter_local().map(|(id, _)| id).collect();
        for &fn_id in &local_fn_ids {
            if let Some(function) = functions_by_id.get(&fn_id) {
                Self::transform_export(module, &functions_returning_ref, fn_id, function)?;
            } else {
                let can_have_locals = guarded_fns.contains(&fn_id);
                Self::transform_local_fn(module, &functions_returning_ref, can_have_locals, fn_id)?;
            }
        }

        if self.process_spills {
            ReferenceSpills::process(
                module,
                local_fn_ids.into_iter().filter(|fn_id| {
                    functions_by_id.contains_key(fn_id) || guarded_fns.contains(fn_id)
                }),
            )?;
        }

        Ok(())
    }

    #[cfg_attr(
        feature = "tracing",
        tracing::instrument(
            level = "trace",
            skip_all,
            ret, err,
            fields(kind = ?function.kind, name = function.name)
        )
    )]
    fn function_id(function: &Function<'_>, module: &Module) -> Result<Option<FunctionId>, Error> {
        Ok(Some(match function.kind {
            FunctionKind::Export => {
                let export = module
                    .exports
                    .iter()
                    .find(|export| export.name == function.name);
                let export = export.ok_or_else(|| Error::NoExport(function.name.to_owned()))?;
                match &export.item {
                    ExportItem::Function(fn_id) => *fn_id,
                    _ => return Err(Error::UnexpectedExportType(function.name.to_owned())),
                }
            }

            FunctionKind::Import(module_name) => {
                let Some(import_id) = module.imports.find(module_name, function.name) else {
                    // The function is declared, but not actually used from the module.
                    // This is fine for us.
                    return Ok(None);
                };
                match module.imports.get(import_id).kind {
                    ImportKind::Function(fn_id) => fn_id,
                    _ => {
                        return Err(Error::UnexpectedImportType {
                            module: module_name.to_owned(),
                            name: function.name.to_owned(),
                        });
                    }
                }
            }
        }))
    }

    #[cfg_attr(
        feature = "tracing",
        tracing::instrument(skip_all, err, fields(name = function.name))
    )]
    #[allow(clippy::needless_collect)] // false positive
    fn transform_export(
        module: &mut Module,
        functions_returning_ref: &HashMap<FunctionId, ValType>,
        fn_id: FunctionId,
        function: &Function<'_>,
    ) -> Result<(), Error> {
        let local_fn = module.funcs.get_mut(fn_id).kind.unwrap_local_mut();
        let (params, results) = patch_type_inner(&module.types, function, local_fn.ty())?;

        let mut locals_mapping = HashMap::new();
        for (idx, ty) in function.types.iter().enumerate() {
            let Some(ty) = reference_type(ty) else {
                continue;
            };
            if let Some(arg) = local_fn.args.get_mut(idx) {
                let new_local = module.locals.add(ty);
                locals_mapping.insert(new_local, *arg);
                *arg = new_local;
            }
        }
        let ref_args: Vec<_> = locals_mapping.keys().copied().collect();

        let mut calls_visitor = RefCallDetector {
            locals: &mut module.locals,
            functions_returning_ref,
            new_locals: HashMap::default(),
        };
        ir::dfs_pre_order_mut(&mut calls_visitor, local_fn, local_fn.entry_block());
        let mut new_locals = calls_visitor.new_locals;
        new_locals.extend(locals_mapping);

        // Determine which `local.get $arg` instructions must be replaced with new arg locals.
        let mut locals_visitor = LocalReplacementCounter::new(ref_args.into_iter(), new_locals);
        ir::dfs_in_order(&mut locals_visitor, local_fn, local_fn.entry_block());
        let mut replacer = LocalReplacer::from(locals_visitor);
        // Clone the function with new function types.
        let mut cloner =
            FunctionCloner::new(FunctionBuilder::new(&mut module.types, &params, &results));
        ir::dfs_in_order(&mut cloner, local_fn, local_fn.entry_block());
        cloner.clone_function(local_fn, &mut replacer);

        Ok(())
    }

    /// What we want to do here and in [`Self::transform_export()`] is to patch some
    /// of locals that have the `i32` type, but must have the `externref` type as per
    /// patched functions. There are two types of such locals:
    ///
    /// - `externref` arguments for exports, which we know by collecting function signatures
    ///   from the custom section
    /// - Locals assigned from calling a function that returns `externref`. We know such functions
    ///   in advance; they are among imported functions (in which case whether a function
    ///   returns an `externref` is determined based on the function sig from the custom section),
    ///   plus the `externref::get` and `externref::get_non_null` functions.
    ///
    /// Locals of the second type can occur in any local function; thus, we need to scan all
    /// of them. We scan for these locals by searching tuples of `call $fn` + `local.set $r` /
    /// `local.tee $r` instructions, where `$fn` is a function returning `externref`.
    /// Thus, we assume that:
    ///
    /// - `call.indirect` is not used to produce `externref`s. This seems to be correct
    ///   for properly produced modules.
    /// - A local is assigned immediately after the call. This *looks* reasonable; besides
    ///   being assigned to a local, an `externref` can only be consumed by a function
    ///   accepting an `externref` argument. Still, this assumption is somewhat shaky.
    ///   Further, it doesn't really work with functions returning multiple results.
    ///
    /// To eliminate these restrictions with 100% certainty, it would be necessary to symbolically
    /// evaluate each local function to determine the contents of the operand stack at all times
    /// (which is a significant part of module validation). Doesn't seem worth the effort right now.
    ///
    /// After all `externref` locals are found, we determine uses (via `local.get $ref`) for each
    /// local, taking into account that a local can be reassigned. For call result locals this
    /// means that we should introduce a new local for each call to be on the safe side.
    /// (We could reuse locals in some cases, but this requires more work.) A single use is
    /// encoded as a tuple (sequence ID, index of `local.get $ref` in the sequence).
    /// Each replacement local retains the nullability of its argument or call result.
    ///
    /// Finally, after collecting all uses, we replace locals with the new ones. For exports,
    /// this process is combined with cloning function code.
    #[cfg_attr(
        feature = "tracing",
        tracing::instrument(level = "trace", skip_all, err, fields(fn_id))
    )]
    fn transform_local_fn(
        module: &mut Module,
        functions_returning_ref: &HashMap<FunctionId, ValType>,
        can_have_locals: bool,
        fn_id: FunctionId,
    ) -> Result<(), Error> {
        let function = module.funcs.get_mut(fn_id);
        let local_fn = function.kind.unwrap_local_mut();

        let mut calls_visitor = RefCallDetector {
            locals: &mut module.locals,
            functions_returning_ref,
            new_locals: HashMap::default(),
        };
        ir::dfs_pre_order_mut(&mut calls_visitor, local_fn, local_fn.entry_block());
        let new_locals = calls_visitor.new_locals;
        if new_locals.is_empty() {
            #[cfg(feature = "tracing")]
            tracing::trace!("no new locals; skipping function transform");
            return Ok(());
        } else if !can_have_locals {
            return Err(Error::UnexpectedCall {
                function_name: function.name.clone(),
                code_offset: function_offset(local_fn),
            });
        }

        #[cfg(feature = "tracing")]
        tracing::debug!(
            ?fn_id,
            new_locals.len = new_locals.len(),
            "replacing function locals"
        );

        // Determine which `local.get $arg` instructions must be replaced with new arg locals.
        let mut locals_visitor = LocalReplacementCounter::new(iter::empty(), new_locals);
        ir::dfs_in_order(&mut locals_visitor, local_fn, local_fn.entry_block());
        let mut replacer = LocalReplacer::from(locals_visitor);
        ir::dfs_pre_order_mut(&mut replacer, local_fn, local_fn.entry_block());
        Ok(())
    }
}

fn function_offset(local_fn: &LocalFunction) -> Option<u32> {
    local_fn
        .block(local_fn.entry_block())
        .iter()
        .next()
        .and_then(|(_, location)| get_offset(*location))
}

/// Visitor to detect calls to functions returning `externref`s and create a new ref local
/// for each call.
#[derive(Debug)]
struct RefCallDetector<'a> {
    locals: &'a mut ModuleLocals,
    functions_returning_ref: &'a HashMap<FunctionId, ValType>,
    /// Mapping from a new local to the old local.
    new_locals: HashMap<LocalId, LocalId>,
}

impl RefCallDetector<'_> {
    fn return_type(&self, instr: &ir::Instr) -> Option<ValType> {
        if let ir::Instr::Call(call) = instr {
            self.functions_returning_ref.get(&call.func).copied()
        } else {
            None
        }
    }

    fn replace_local(&mut self, local: &mut LocalId, ty: ValType) {
        let new_local = self.locals.add(ty);
        self.new_locals.insert(new_local, *local);
        *local = new_local;
    }
}

impl ir::VisitorMut for RefCallDetector<'_> {
    fn start_instr_seq_mut(&mut self, instr_seq: &mut ir::InstrSeq) {
        let mut ref_on_top_of_stack = None;
        for (instr, _) in &mut instr_seq.instrs {
            match (instr, ref_on_top_of_stack) {
                (ir::Instr::LocalSet(local_set), Some(ty)) => {
                    self.replace_local(&mut local_set.local, ty);
                    ref_on_top_of_stack = None;
                }
                (ir::Instr::LocalTee(local_tee), Some(ty)) => {
                    self.replace_local(&mut local_tee.local, ty);
                }
                (instr, _) => {
                    ref_on_top_of_stack = self.return_type(instr);
                }
            }
        }
    }
}

#[derive(Debug, Default)]
struct LocalState {
    replacements: HashMap<ir::InstrSeqId, Vec<Option<LocalId>>>,
    current_replacement: Option<LocalId>,
}

/// Visitor counting mentions of `externref` locals in patched functions.
///
/// It is valid to reassign param locals via `local.set` or `local.tee`
/// (and Rust frequently does this in practice).
/// Since we change the local type from `i32` to `externref`, we need to track reassignments,
/// and not change the local ID after reassignment (since it should retain the old `i32` type).
#[derive(Debug)]
struct LocalReplacementCounter {
    locals: HashMap<LocalId, LocalState>,
    new_locals: HashMap<LocalId, LocalId>,
    current_seqs: Vec<ir::InstrSeqId>,
}

impl LocalReplacementCounter {
    fn new(ref_args: impl Iterator<Item = LocalId>, new_locals: HashMap<LocalId, LocalId>) -> Self {
        let mut locals: HashMap<_, _> = new_locals
            .values()
            .map(|local_id| (*local_id, LocalState::default()))
            .collect();
        for arg in ref_args {
            let old_local = new_locals[&arg];
            locals.get_mut(&old_local).unwrap().current_replacement = Some(arg);
        }

        Self {
            locals,
            new_locals,
            current_seqs: vec![],
        }
    }

    fn visit_assignment(&mut self, local: LocalId) {
        if let Some(state) = self.locals.get_mut(&local) {
            state.current_replacement = None;
        } else if let Some(old_local) = self.new_locals.get(&local) {
            let state = self.locals.get_mut(old_local).unwrap();
            state.current_replacement = Some(local);
        }
    }
}

impl ir::Visitor<'_> for LocalReplacementCounter {
    fn start_instr_seq(&mut self, instr_seq: &ir::InstrSeq) {
        self.current_seqs.push(instr_seq.id());
    }

    fn end_instr_seq(&mut self, _: &ir::InstrSeq) {
        self.current_seqs.pop();
    }

    fn visit_local_get(&mut self, instr: &ir::LocalGet) {
        let local_id = instr.local;
        let current_seq = *self.current_seqs.last().unwrap();
        if let Some(state) = self.locals.get_mut(&local_id) {
            state
                .replacements
                .entry(current_seq)
                .or_default()
                .push(state.current_replacement);
        }
    }

    fn visit_local_set(&mut self, instr: &ir::LocalSet) {
        self.visit_assignment(instr.local);
    }

    fn visit_local_tee(&mut self, instr: &ir::LocalTee) {
        self.visit_assignment(instr.local);
    }
}

#[derive(Debug)]
struct LocalReplacer {
    locals: HashMap<LocalId, LocalState>,
    current_seqs: Vec<ir::InstrSeqId>,
}

impl LocalReplacer {
    fn take_replacement(&mut self, seq: ir::InstrSeqId, local: LocalId) -> Option<LocalId> {
        if let Some(state) = self.locals.get_mut(&local)
            && let Some(replacements) = state.replacements.get_mut(&seq)
        {
            return replacements.pop().flatten();
        }
        None
    }
}

impl From<LocalReplacementCounter> for LocalReplacer {
    fn from(counter: LocalReplacementCounter) -> Self {
        // Reverse all replacements to pop them in `Self::take_replacement()` in proper order.
        let mut locals = counter.locals;
        for state in locals.values_mut() {
            for replacements in state.replacements.values_mut() {
                replacements.reverse();
            }
        }

        Self {
            locals,
            current_seqs: vec![],
        }
    }
}

impl ir::VisitorMut for LocalReplacer {
    fn start_instr_seq_mut(&mut self, instr_seq: &mut ir::InstrSeq) {
        self.current_seqs.push(instr_seq.id());
    }

    fn end_instr_seq_mut(&mut self, _: &mut ir::InstrSeq) {
        self.current_seqs.pop();
    }

    fn visit_local_get_mut(&mut self, instr: &mut ir::LocalGet) {
        let seq = *self.current_seqs.last().unwrap();
        if let Some(replacement) = self.take_replacement(seq, instr.local) {
            instr.local = replacement;
        }
    }
}

/// Visitor for function cloning.
#[derive(Debug)]
struct FunctionCloner {
    builder: FunctionBuilder,
    sequence_mapping: HashMap<ir::InstrSeqId, ir::InstrSeqId>,
}

impl FunctionCloner {
    fn new(builder: FunctionBuilder) -> Self {
        Self {
            builder,
            sequence_mapping: HashMap::new(),
        }
    }

    fn clone_function(self, local_fn: &mut LocalFunction, replacer: &mut LocalReplacer) {
        let mut builder = self.builder;
        // We cannot use `VisitorMut` here because we're switching arenas for `InstrSeqId`s.
        for (old_id, new_id) in &self.sequence_mapping {
            let seq = local_fn.block_mut(*old_id);
            let mut instructions = mem::take(&mut seq.instrs);
            for (instr, _) in &mut instructions {
                match instr {
                    ir::Instr::Block(ir::Block { seq })
                    | ir::Instr::Loop(ir::Loop { seq })
                    | ir::Instr::Br(ir::Br { block: seq })
                    | ir::Instr::BrIf(ir::BrIf { block: seq }) => {
                        *seq = self.sequence_mapping[seq];
                    }

                    ir::Instr::IfElse(ir::IfElse {
                        consequent,
                        alternative,
                    }) => {
                        *consequent = self.sequence_mapping[consequent];
                        *alternative = self.sequence_mapping[alternative];
                    }
                    ir::Instr::BrTable(ir::BrTable { blocks, default }) => {
                        for block in blocks.iter_mut() {
                            *block = self.sequence_mapping[block];
                        }
                        *default = self.sequence_mapping[default];
                    }

                    ir::Instr::LocalGet(ir::LocalGet { local }) => {
                        if let Some(new_local) = replacer.take_replacement(*old_id, *local) {
                            *local = new_local;
                        }
                    }

                    _ => { /* Do nothing */ }
                }
            }

            *builder.instr_seq(*new_id).instrs_mut() = instructions;
        }

        *local_fn.builder_mut() = builder;
    }
}

impl ir::Visitor<'_> for FunctionCloner {
    fn start_instr_seq(&mut self, instr_seq: &ir::InstrSeq) {
        let new_id = if self.sequence_mapping.is_empty() {
            // entry block
            self.builder.func_body().id()
        } else {
            self.builder.dangling_instr_seq(instr_seq.ty).id()
        };
        self.sequence_mapping.insert(instr_seq.id(), new_id);
    }
}

#[cfg_attr(
    feature = "tracing",
    tracing::instrument(
        skip_all,
        err,
        fields(module = fn_module(&function.kind), name = function.name)
    )
)]
fn transform_import(
    module: &mut Module,
    function: &Function<'_>,
    fn_id: FunctionId,
) -> Result<(), Error> {
    let imported_fn = module.funcs.get_mut(fn_id).kind.unwrap_import_mut();
    let patched_ty = patch_type(&mut module.types, function, imported_fn.ty)?;
    imported_fn.ty = patched_ty;
    Ok(())
}

fn patch_type(
    types: &mut ModuleTypes,
    function: &Function<'_>,
    ty: TypeId,
) -> Result<TypeId, Error> {
    let (params, results) = patch_type_inner(types, function, ty)?;
    Ok(types.add(&params, &results))
}

fn patch_type_inner(
    types: &ModuleTypes,
    function: &Function<'_>,
    ty: TypeId,
) -> Result<(Vec<ValType>, Vec<ValType>), Error> {
    let (params, results) = types.params_results(ty);
    if params.len() + results.len() != function.types.len() {
        return Err(Error::UnexpectedArity {
            module: fn_module(&function.kind).map(str::to_owned),
            name: function.name.to_owned(),
            expected_arity: function.types.len(),
            real_arity: params.len() + results.len(),
        });
    }

    let mut new_params = params.to_vec();
    let mut new_results = results.to_vec();
    for (idx, ty) in function.types.iter().enumerate() {
        let Some(ty) = reference_type(ty) else {
            continue;
        };
        let placement = if idx < params.len() {
            &mut new_params[idx]
        } else {
            &mut new_results[idx - params.len()]
        };

        if *placement != ValType::I32 {
            return Err(Error::UnexpectedType {
                module: fn_module(&function.kind).map(str::to_owned),
                name: function.name.to_owned(),
                location: if idx < params.len() {
                    Location::Arg(idx)
                } else {
                    Location::ReturnType(idx - params.len())
                },
                real_type: *placement,
            });
        }
        *placement = ty;
    }

    #[cfg(feature = "tracing")]
    tracing::info!(
        ?params,
        ?results,
        ?new_params,
        ?new_results,
        "replaced function signature"
    );
    Ok((new_params, new_results))
}

fn reference_type(ty: ValueType) -> Option<ValType> {
    match ty {
        ValueType::Other => None,
        ValueType::NonNullExternref => Some(NON_NULL_EXTERNREF),
        ValueType::NullableExternref => Some(EXTERNREF),
    }
}

fn fn_module<'a>(fn_kind: &FunctionKind<'a>) -> Option<&'a str> {
    match fn_kind {
        FunctionKind::Export => None,
        FunctionKind::Import(module) => Some(*module),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn detecting_calls_to_functions_returning_ref() {
        const MODULE_BYTES: &[u8] = br#"
            (module
                (import "test" "function" (func $get_ref (result i32)))

                (func (export "test") (param $ref i32)
                    (local $x i32)
                    (local.set $x (local.get $ref)) ;; new local not required
                    (local.set $x (call $get_ref)) ;; new local required
                    (drop (local.get $x)) ;; new local used
                    (drop (local.tee $x (local.get $ref))) ;; existing local $x should be used
                    (drop (local.get $x))
                    (drop (call $get_ref))
                )
            )
        "#;

        let module = wat::parse_bytes(MODULE_BYTES).unwrap();
        let mut module = Module::from_buffer(&module).unwrap();
        let functions_returning_ref: HashMap<_, _> = module
            .funcs
            .iter()
            .filter_map(|function| {
                if matches!(&function.kind, walrus::FunctionKind::Import(_)) {
                    Some((function.id(), EXTERNREF))
                } else {
                    None
                }
            })
            .collect();

        let fn_id = module
            .exports
            .iter()
            .find_map(|export| (export.name == "test").then_some(export.item));
        let ExportItem::Function(fn_id) = fn_id.unwrap() else {
            unreachable!()
        };

        ProcessingState::transform_local_fn(&mut module, &functions_returning_ref, true, fn_id)
            .unwrap();

        let ref_locals: Vec<_> = module
            .locals
            .iter()
            .filter(|local| local.ty() == EXTERNREF)
            .collect();
        assert_eq!(ref_locals.len(), 1, "{ref_locals:?}");
        let ref_local_id = ref_locals[0].id();

        let local_fn = module.funcs.get(fn_id).kind.unwrap_local();
        let mut mentions = LocalMentions::default();
        ir::dfs_in_order(&mut mentions, local_fn, local_fn.entry_block());
        assert_eq!(mentions.local_counts[&ref_local_id], 2);
    }

    #[derive(Debug, Default)]
    struct LocalMentions {
        local_counts: HashMap<LocalId, usize>,
    }

    impl ir::Visitor<'_> for LocalMentions {
        fn visit_local_id(&mut self, local_id: &LocalId) {
            *self.local_counts.entry(*local_id).or_default() += 1;
        }
    }
}
