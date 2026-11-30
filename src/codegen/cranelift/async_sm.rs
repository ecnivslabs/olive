use super::imports::{cl_type, type_descriptor};
use super::{CraneliftCodegen, KIND_SM_FUTURE, POLL_PENDING, SmAwaitPoint};
use crate::mir::{Constant, Local, MirFunction, Operand, StatementKind, TerminatorKind};
use cranelift::codegen::ir::BlockArg;
use cranelift::prelude::*;
use cranelift_module::{FuncId, Module};
use rustc_hash::FxHashMap as HashMap;

/// Packed `(file_id << 32) | line` of the `await` statement an await point
/// sits on, so `debug_sm_suspend` can record where the frame parked -- the
/// same packing `mir::debug_hooks` uses for a breakpoint key.
fn sm_await_line(func: &MirFunction, ap: &SmAwaitPoint) -> i64 {
    let span = func.basic_blocks[ap.bb_idx].statements[ap.stmt_idx].span;
    ((span.file_id as i64) << 32) | (span.line as i64)
}

impl<M: Module> CraneliftCodegen<M> {
    pub(super) fn analyze_async_sm(func: &MirFunction) -> Option<Vec<SmAwaitPoint>> {
        let n_bbs = func.basic_blocks.len();
        let mut visited = vec![false; n_bbs];

        let mut queue = std::collections::VecDeque::new();
        queue.push_back(0usize);
        let mut order = Vec::new();
        while let Some(bb_idx) = queue.pop_front() {
            if visited[bb_idx] {
                continue;
            }
            visited[bb_idx] = true;
            order.push(bb_idx);
            let bb = &func.basic_blocks[bb_idx];
            if let Some(term) = &bb.terminator {
                match &term.kind {
                    TerminatorKind::Goto { target } => queue.push_back(target.0),
                    TerminatorKind::SwitchInt {
                        targets, otherwise, ..
                    } => {
                        for (_, t) in targets {
                            queue.push_back(t.0);
                        }
                        queue.push_back(otherwise.0);
                    }
                    _ => {}
                }
            }
        }
        let mut points = Vec::new();
        for bb_idx in order {
            let bb = &func.basic_blocks[bb_idx];
            for (stmt_idx, stmt) in bb.statements.iter().enumerate() {
                if let StatementKind::Assign(
                    result_local,
                    crate::mir::Rvalue::Call {
                        func: Operand::Constant(Constant::Function(name)),
                        args,
                    },
                ) = &stmt.kind
                    && name == "__olive_await"
                    && let Some(sub_op) = args.first()
                {
                    let sub_local = match sub_op {
                        Operand::Copy(l) | Operand::Move(l) => *l,
                        _ => return None,
                    };
                    points.push(SmAwaitPoint {
                        bb_idx,
                        stmt_idx,
                        result_local: *result_local,
                        sub_future_local: sub_local,
                    });
                }
            }
        }
        if points.is_empty() {
            None
        } else {
            Some(points)
        }
    }

    /// Debug `fn_id` for `func` when this is a `pit debug` session's codegen,
    /// so its poll can drive the persistent-shadow-frame hooks. `None` on a
    /// plain `pit run`/AOT build, where the SM poll stays hook-free and the
    /// state machine compiles byte-for-byte as before.
    fn sm_debug_fn_id(&self, func: &MirFunction) -> Option<u32> {
        if !self.debug_dual_variant {
            return None;
        }
        let base = func.name.strip_suffix("$debug").unwrap_or(&func.name);
        self.debug_sm_fn_ids.get(base).copied()
    }

    fn emit_debug_call(&mut self, builder: &mut FunctionBuilder, name: &str, args: &[Value]) {
        let id = *self
            .func_ids
            .get(name)
            .unwrap_or_else(|| panic!("missing {name}"));
        let r = self.module.declare_func_in_func(id, builder.func);
        builder.ins().call(r, args);
    }

    pub(super) fn translate_async_sm_poll(
        &mut self,
        func: &MirFunction,
        await_points: &[SmAwaitPoint],
    ) {
        let debug_fn_id = self.sm_debug_fn_id(func);
        let poll_name = format!("{}__sm_poll", func.name);
        let poll_id = *self.func_ids.get(&poll_name).expect("missing func");
        let num_locals = func.locals.len();
        let n_awaits = await_points.len();
        let n_bbs = func.basic_blocks.len();
        let mf = MemFlags::trusted();

        let frame_off = |local: Local| -> i32 { ((local.0 + 2) * 8) as i32 };

        let mut ctx = self.module.make_context();
        ctx.func.signature.params.push(AbiParam::new(types::I64));
        ctx.func.signature.returns.push(AbiParam::new(types::I64));
        let mut bctx = FunctionBuilderContext::new();
        let mut builder = FunctionBuilder::new(&mut ctx.func, &mut bctx);

        let mut vars: HashMap<Local, Variable> = HashMap::default();
        for (i, decl) in func.locals.iter().enumerate() {
            vars.insert(Local(i), builder.declare_var(cl_type(&decl.ty)));
        }
        let frame_var = builder.declare_var(types::I64);

        let mut bb_awaits: Vec<Vec<usize>> = vec![Vec::new(); n_bbs];
        for (idx, ap) in await_points.iter().enumerate() {
            bb_awaits[ap.bb_idx].push(idx);
        }
        let n_segs: Vec<usize> = (0..n_bbs).map(|i| bb_awaits[i].len() + 1).collect();

        let entry_blk = builder.create_block();
        let dispatch_blk = builder.create_block();
        let done_blk = builder.create_block();
        let state_blks: Vec<Block> = (0..=n_awaits).map(|_| builder.create_block()).collect();
        let seg_blks: Vec<Vec<Block>> = (0..n_bbs)
            .map(|i| (0..n_segs[i]).map(|_| builder.create_block()).collect())
            .collect();

        builder.switch_to_block(entry_blk);
        builder.seal_block(entry_blk);
        builder.append_block_params_for_function_params(entry_blk);
        let frame_ptr = builder.block_params(entry_blk)[0];
        for (i, decl) in func.locals.iter().enumerate() {
            let ty = cl_type(&decl.ty);
            let z = super::imports::typed_zero(&mut builder, ty);
            builder.def_var(vars[&Local(i)], z);
        }
        builder.def_var(frame_var, frame_ptr);
        if let Some(fid) = debug_fn_id {
            let fidv = builder.ins().iconst(types::I64, fid as i64);
            self.emit_debug_call(&mut builder, "__olive_debug_sm_resume", &[frame_ptr, fidv]);
        }
        builder.ins().jump(dispatch_blk, &[]);
        builder.switch_to_block(dispatch_blk);
        builder.seal_block(dispatch_blk);

        let frame_d = builder.use_var(frame_var);
        let state_val = builder.ins().load(types::I64, mf, frame_d, 0);
        let mut sw = cranelift::frontend::Switch::new();
        for (k, &blk) in state_blks.iter().enumerate() {
            sw.set_entry(k as u128, blk);
        }
        sw.emit(&mut builder, state_val, done_blk);
        for blk in &state_blks {
            builder.seal_block(*blk);
        }
        builder.seal_block(done_blk);

        builder.switch_to_block(state_blks[0]);
        {
            let frame_s = builder.use_var(frame_var);
            for i in 1..=func.arg_count {
                let local = Local(i);
                let ty = cl_type(&func.locals[i].ty);
                let val = builder.ins().load(ty, mf, frame_s, frame_off(local));
                builder.def_var(vars[&local], val);
            }
        }
        builder.ins().jump(seg_blks[0][0], &[]);

        for k in 1..=n_awaits {
            let ap = &await_points[k - 1];
            let seg_idx_in_bb = bb_awaits[ap.bb_idx]
                .iter()
                .position(|&i| i == k - 1)
                .unwrap();
            let resume_seg = seg_idx_in_bb + 1;

            builder.switch_to_block(state_blks[k]);
            {
                let frame_s = builder.use_var(frame_var);
                for i in 0..num_locals {
                    let local = Local(i);
                    let ty = cl_type(&func.locals[i].ty);
                    let val = builder.ins().load(ty, mf, frame_s, frame_off(local));
                    builder.def_var(vars[&local], val);
                }
                let sub_future = builder.ins().load(types::I64, mf, frame_s, 8);
                let sm_poll_id = *self
                    .func_ids
                    .get("__olive_sm_poll")
                    .expect("missing __olive_sm_poll");
                let sm_poll_ref = self.module.declare_func_in_func(sm_poll_id, builder.func);
                let result_slot = builder.create_sized_stack_slot(StackSlotData::new(
                    StackSlotKind::ExplicitSlot,
                    8,
                    3,
                ));
                let result_ptr = builder.ins().stack_addr(types::I64, result_slot, 0);
                let poll_call = builder.ins().call(sm_poll_ref, &[sub_future, result_ptr]);
                let ready = builder.inst_results(poll_call)[0];

                let pend_c = builder.ins().iconst(types::I64, POLL_PENDING);
                let is_pend = builder.ins().icmp_imm(IntCC::Equal, ready, 0);

                let pend_blk = builder.create_block();
                let cont_blk = builder.create_block();
                builder.ins().brif(is_pend, pend_blk, &[], cont_blk, &[]);

                builder.seal_block(pend_blk);
                builder.switch_to_block(pend_blk);
                if debug_fn_id.is_some() {
                    let fp = builder.use_var(frame_var);
                    let line = builder.ins().iconst(types::I64, sm_await_line(func, ap));
                    self.emit_debug_call(&mut builder, "__olive_debug_sm_suspend", &[fp, line]);
                }
                builder.ins().return_(&[pend_c]);

                builder.seal_block(cont_blk);
                builder.switch_to_block(cont_blk);
                let frame_c = builder.use_var(frame_var);
                for i in 0..num_locals {
                    let local = Local(i);
                    let ty = cl_type(&func.locals[i].ty);
                    let val = builder.ins().load(ty, mf, frame_c, frame_off(local));
                    builder.def_var(vars[&local], val);
                }
                let poll_result = builder.ins().stack_load(types::I64, result_slot, 0);
                let value = super::async_abi::from_word(
                    &mut builder,
                    poll_result,
                    &func.locals[ap.result_local.0].ty,
                );
                builder.def_var(vars[&ap.result_local], value);
            }
            builder.ins().jump(seg_blks[ap.bb_idx][resume_seg], &[]);
        }

        for bb_i in 0..n_bbs {
            let bb = func.basic_blocks[bb_i].clone();
            for seg_j in 0..n_segs[bb_i] {
                builder.switch_to_block(seg_blks[bb_i][seg_j]);

                let start_stmt = if seg_j == 0 {
                    0
                } else {
                    await_points[bb_awaits[bb_i][seg_j - 1]].stmt_idx + 1
                };
                let (end_stmt, maybe_ap_idx) = if seg_j < bb_awaits[bb_i].len() {
                    let ap_idx = bb_awaits[bb_i][seg_j];
                    (await_points[ap_idx].stmt_idx, Some(ap_idx))
                } else {
                    (bb.statements.len(), None)
                };

                for stmt in &bb.statements[start_stmt..end_stmt] {
                    Self::translate_statement(
                        func,
                        &mut self.module,
                        &self.func_ids,
                        &self.string_ids,
                        &self.struct_fields,
                        &self.field_types,
                        &self.enum_defs,
                        &self.c_struct_offsets,
                        &self.c_struct_names,
                        &self.c_struct_sizes,
                        &self.c_struct_destructors,
                        &self.ffi_vararg_ptrs,
                        &self.ffi_vararg_ids,
                        &self.ffi_entries,
                        &self.dispatch_ids,
                        // SM-poll bodies are excluded from `count_any_add_sites`
                        // (see kind_history.rs), so they must never touch the real
                        // cursor -- an empty slice makes any lookup here always
                        // fall back to the unprofiled call, by construction.
                        &[],
                        &mut 0usize,
                        &Default::default(),
                        &mut builder,
                        stmt,
                        &vars,
                        &self.loc_ids,
                        None,
                        !self.aot,
                    );
                }

                if let Some(ap_idx) = maybe_ap_idx {
                    let ap = &await_points[ap_idx];
                    let frame_sw = builder.use_var(frame_var);
                    for i in 0..num_locals {
                        let local = Local(i);
                        let val = builder.use_var(vars[&local]);
                        builder.ins().store(mf, val, frame_sw, frame_off(local));
                    }

                    let sub_fv = builder.use_var(vars[&ap.sub_future_local]);
                    builder.ins().store(mf, sub_fv, frame_sw, 8);
                    let new_st = builder.ins().iconst(types::I64, (ap_idx + 1) as i64);
                    builder.ins().store(mf, new_st, frame_sw, 0);
                    if debug_fn_id.is_some() {
                        let line = builder.ins().iconst(types::I64, sm_await_line(func, ap));
                        self.emit_debug_call(
                            &mut builder,
                            "__olive_debug_sm_suspend",
                            &[frame_sw, line],
                        );
                    }
                    let pv = builder.ins().iconst(types::I64, POLL_PENDING);
                    builder.ins().return_(&[pv]);
                } else {
                    match bb.terminator.as_ref().map(|t| t.kind.clone()) {
                        Some(TerminatorKind::Return) => {
                            let ret_val = builder.use_var(vars[&Local(0)]);
                            let ret_val = super::async_abi::to_word(
                                &mut builder,
                                ret_val,
                                &func.locals[0].ty,
                            );
                            let frame_r = builder.use_var(frame_var);
                            let done_s = builder.ins().iconst(types::I64, -1i64);
                            builder.ins().store(mf, done_s, frame_r, 0);
                            // Cache the result in the now-free sub-future slot so
                            // a resuming caller that re-polls this completed
                            // machine through `__olive_sm_poll` harvests the real
                            // value (`done_blk` returns it), not a zero. The
                            // executor only reads slot 8 on a Pending return, so
                            // overwriting it on completion is safe.
                            builder.ins().store(mf, ret_val, frame_r, 8);
                            if debug_fn_id.is_some() {
                                self.emit_debug_call(
                                    &mut builder,
                                    "__olive_debug_sm_done",
                                    &[frame_r],
                                );
                            }
                            builder.ins().return_(&[ret_val]);
                        }
                        Some(TerminatorKind::Goto { target }) => {
                            builder.ins().jump(seg_blks[target.0][0], &[]);
                        }
                        Some(TerminatorKind::SwitchInt {
                            discr,
                            targets,
                            otherwise,
                        }) => {
                            let val = Self::translate_operand(
                                &mut builder,
                                &discr,
                                &vars,
                                &self.string_ids,
                                &mut self.module,
                                &self.func_ids,
                            );
                            if targets.len() == 1 && targets[0].0 == 1 {
                                let cond = builder.ins().icmp_imm(IntCC::NotEqual, val, 0);
                                builder.ins().brif(
                                    cond,
                                    seg_blks[targets[0].1.0][0],
                                    &[],
                                    seg_blks[otherwise.0][0],
                                    &[],
                                );
                            } else {
                                let mut sw2 = cranelift::frontend::Switch::new();
                                for (v, t) in &targets {
                                    sw2.set_entry(*v as u128, seg_blks[t.0][0]);
                                }
                                sw2.emit(&mut builder, val, seg_blks[otherwise.0][0]);
                            }
                        }
                        Some(TerminatorKind::Unreachable) | None => {
                            builder.ins().trap(TrapCode::unwrap_user(1));
                        }
                    }
                }
            }
        }

        // A re-poll of an already-completed machine (a resuming caller
        // harvesting its result) returns the value cached in slot 8 by the
        // completion path above, not zero.
        builder.switch_to_block(done_blk);
        let frame_done = builder.use_var(frame_var);
        let cached = builder.ins().load(types::I64, mf, frame_done, 8);
        builder.ins().return_(&[cached]);

        for seg_row in &seg_blks {
            for &blk in seg_row {
                builder.seal_block(blk);
            }
        }

        builder.finalize();
        self.module.define_function(poll_id, &mut ctx).unwrap();
    }

    pub(super) fn generate_sm_wrapper(&mut self, func: &MirFunction) {
        let poll_name = format!("{}__sm_poll", func.name);
        let poll_fn_id = *self.func_ids.get(&poll_name).expect("missing func");
        let num_locals = func.locals.len();
        let arg_count = func.arg_count;
        // One trailing word per parameter holds its drop descriptor. Cancellation
        // skips the poll body, so the runtime uses these to release captures it
        // relocated into the process-lifetime arena at call time.
        let frame_size = ((num_locals + 2 + arg_count) * 8) as i64;

        let mut ctx = self.module.make_context();
        for i in 0..func.arg_count {
            let ty = &func.locals[i + 1].ty;
            ctx.func.signature.params.push(AbiParam::new(cl_type(ty)));
        }
        ctx.func.signature.returns.push(AbiParam::new(types::I64));

        let mut bctx = FunctionBuilderContext::new();
        let mut builder = FunctionBuilder::new(&mut ctx.func, &mut bctx);
        let entry = builder.create_block();
        builder.switch_to_block(entry);
        builder.seal_block(entry);
        builder.append_block_params_for_function_params(entry);
        let params: Vec<Value> = builder.block_params(entry).to_vec();

        let mf = MemFlags::trusted();
        let alloc_id = *self
            .func_ids
            .get("__olive_sm_alloc")
            .expect("missing __olive_sm_alloc");
        let alloc_ref = self.module.declare_func_in_func(alloc_id, builder.func);

        let fsz = builder.ins().iconst(types::I64, frame_size);
        let frame_call = builder.ins().call(alloc_ref, &[fsz]);
        let frame_ptr = builder.inst_results(frame_call)[0];

        let zero = builder.ins().iconst(types::I64, 0);
        builder.ins().store(mf, zero, frame_ptr, 0);

        let mut captured = Vec::with_capacity(arg_count);
        for (i, &param) in params.iter().enumerate() {
            let param = self.capture_async_arg(&mut builder, param, &func.locals[i + 1].ty);
            let offset = ((i + 3) * 8) as i32;
            builder.ins().store(mf, param, frame_ptr, offset);
            captured.push(param);
        }

        for (i, (decl, captured_word)) in func
            .locals
            .iter()
            .skip(1)
            .take(arg_count)
            .zip(captured.iter())
            .enumerate()
        {
            let ty = &decl.ty;
            let skipped = !ty.needs_drop()
                || matches!(
                    super::imports::concrete_ty(ty),
                    crate::semantic::types::Type::Struct(name, _, _)
                        if self.c_struct_names.contains(name)
                );
            let desc_word = if skipped {
                zero
            } else if matches!(
                super::imports::concrete_ty(ty),
                crate::semantic::types::Type::Fn(..)
            ) {
                // A closure carries its free descriptor at offset 16. The
                // static Type::Fn descriptor is D_INT, which would skip the
                // capture entirely during cancellation cleanup.
                let copy = builder.create_block();
                let done = builder.create_block();
                builder.append_block_param(done, types::I64);
                let nonnull = builder.ins().icmp_imm(IntCC::NotEqual, *captured_word, 0);
                builder
                    .ins()
                    .brif(nonnull, copy, &[], done, &[BlockArg::Value(zero)]);
                builder.seal_block(copy);
                builder.switch_to_block(copy);
                let tagged = builder
                    .ins()
                    .load(types::I64, MemFlags::new(), *captured_word, 16);
                let desc = builder.ins().band_imm(tagged, !7);
                builder.ins().jump(done, &[BlockArg::Value(desc)]);
                builder.seal_block(done);
                builder.switch_to_block(done);
                builder.block_params(done)[0]
            } else {
                let desc =
                    type_descriptor(ty, &self.struct_fields, &self.field_types, &self.enum_defs);
                self.intern_attr_string(&desc);
                let data_id = self.string_ids[&desc];
                super::setup::strings::literal_body(&mut builder, &mut self.module, data_id)
            };
            builder
                .ins()
                .store(mf, desc_word, frame_ptr, ((num_locals + 2 + i) * 8) as i32);
        }

        let future_sz = builder.ins().iconst(types::I64, 64);
        let fut_call = builder.ins().call(alloc_ref, &[future_sz]);
        let fut_ptr = builder.inst_results(fut_call)[0];

        let kind_val = builder.ins().iconst(types::I64, KIND_SM_FUTURE);
        builder.ins().store(mf, kind_val, fut_ptr, 0);

        let poll_ref = self.module.declare_func_in_func(poll_fn_id, builder.func);
        let poll_addr = builder.ins().func_addr(types::I64, poll_ref);
        builder.ins().store(mf, poll_addr, fut_ptr, 8);
        builder.ins().store(mf, frame_ptr, fut_ptr, 16);
        builder.ins().store(mf, zero, fut_ptr, 24);
        let result_desc = type_descriptor(
            &func.locals[0].ty,
            &self.struct_fields,
            &self.field_types,
            &self.enum_defs,
        );
        self.intern_attr_string(&result_desc);
        let data_id = self.string_ids[&result_desc];
        let desc_ptr = super::setup::strings::literal_body(&mut builder, &mut self.module, data_id);
        builder.ins().store(mf, desc_ptr, fut_ptr, 32);
        builder.ins().store(mf, fsz, fut_ptr, 40);
        builder.ins().store(mf, zero, fut_ptr, 48);
        let zero_flag = builder.ins().iconst(types::I8, 0);
        builder.ins().store(mf, zero_flag, fut_ptr, 56);
        builder.ins().store(mf, zero_flag, fut_ptr, 57);
        let count_val = builder.ins().iconst(types::I16, arg_count as i64);
        builder.ins().store(mf, count_val, fut_ptr, 58);

        builder.ins().return_(&[fut_ptr]);
        builder.finalize();

        let wrapper_id = *self.func_ids.get(&func.name).expect("missing func");
        self.module.define_function(wrapper_id, &mut ctx).unwrap();
    }

    pub(super) fn generate_async_wrapper(&mut self, func: &MirFunction) {
        let body_name = format!("{}__async_body", func.name);
        let body_func_id = *self.func_ids.get(&body_name).expect("missing func");
        let wrapper_id = *self.func_ids.get(&func.name).expect("missing func");
        self.generate_async_wrapper_body(func, body_func_id, wrapper_id);
    }

    /// Builds the heap-callback-and-`olive_spawn_task` wrapper for `func`,
    /// under whichever already-declared `wrapper_id` symbol the caller
    /// wants it compiled as -- `generate_async_wrapper` uses this for a
    /// function's plain exported name, `debug_variant::install_debug_variant`
    /// for its `$debug` name, so a non-state-machine async fn's debug
    /// variant is a real spawn-and-run wrapper too, not the raw body called
    /// inline on whichever thread is calling it.
    pub(super) fn generate_async_wrapper_body(
        &mut self,
        func: &MirFunction,
        body_func_id: FuncId,
        wrapper_id: FuncId,
    ) {
        let invoke_id = self.generate_async_invoke(func, body_func_id, wrapper_id);
        let mut ctx = self.module.make_context();
        for i in 0..func.arg_count {
            let ty = &func.locals[i + 1].ty;
            ctx.func.signature.params.push(AbiParam::new(cl_type(ty)));
        }
        ctx.func.signature.returns.push(AbiParam::new(types::I64));

        let mut builder_ctx = FunctionBuilderContext::new();
        let mut builder = FunctionBuilder::new(&mut ctx.func, &mut builder_ctx);

        let entry = builder.create_block();
        builder.switch_to_block(entry);
        builder.seal_block(entry);
        builder.append_block_params_for_function_params(entry);
        let params: Vec<Value> = builder.block_params(entry).to_vec();

        let callback_size = 8i64 * (3 + func.arg_count as i64);

        let alloc_id = *self
            .func_ids
            .get("__olive_alloc")
            .expect("missing __olive_alloc");
        let alloc_ref = self.module.declare_func_in_func(alloc_id, builder.func);
        let size_val = builder.ins().iconst(types::I64, callback_size);
        let call = builder.ins().call(alloc_ref, &[size_val]);
        let cb_ptr = builder.inst_results(call)[0];

        let body_ref = self.module.declare_func_in_func(invoke_id, builder.func);
        let fn_ptr_val = builder.ins().func_addr(types::I64, body_ref);
        // Heap blob, not stack. trusted() implies no-aliasing.
        let mf = MemFlags::new();
        builder.ins().store(mf, fn_ptr_val, cb_ptr, 0);

        let nargs_val = builder.ins().iconst(types::I64, func.arg_count as i64);
        builder.ins().store(mf, nargs_val, cb_ptr, 8);

        let result_desc = type_descriptor(
            &func.locals[0].ty,
            &self.struct_fields,
            &self.field_types,
            &self.enum_defs,
        );
        self.intern_attr_string(&result_desc);
        let data_id = self.string_ids[&result_desc];
        let desc_ptr = super::setup::strings::literal_body(&mut builder, &mut self.module, data_id);
        builder.ins().store(mf, desc_ptr, cb_ptr, 16);

        for (i, &arg) in params.iter().enumerate() {
            let decl = &func.locals[i + 1];
            let stored = self.capture_async_arg(&mut builder, arg, &decl.ty);
            let word = super::async_abi::to_word(&mut builder, stored, &decl.ty);
            builder.ins().store(mf, word, cb_ptr, 8 * (3 + i) as i32);
        }

        let spawn_id = *self
            .func_ids
            .get("__olive_spawn_task")
            .expect("missing __olive_spawn_task");
        let spawn_ref = self.module.declare_func_in_func(spawn_id, builder.func);
        let call = builder.ins().call(spawn_ref, &[cb_ptr]);
        let future_ptr = builder.inst_results(call)[0];

        builder.ins().return_(&[future_ptr]);
        builder.finalize();

        self.module.define_function(wrapper_id, &mut ctx).unwrap();
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::mir::{
        BasicBlock, BasicBlockId, Constant, Local, LocalDecl, MirFunction, Operand, Statement,
        StatementKind, Terminator, TerminatorKind,
    };
    use crate::semantic::types::Type;

    fn make_sync_func() -> MirFunction {
        MirFunction {
            name: "sync_fn".into(),
            locals: vec![],
            basic_blocks: vec![BasicBlock {
                statements: vec![],
                terminator: Some(Terminator {
                    kind: TerminatorKind::Return,
                    span: Default::default(),
                }),
            }],
            arg_count: 0,
            vararg_idx: None,
            kwarg_idx: None,
            param_names: vec![],
            is_async: false,
        }
    }

    fn make_async_func_no_await() -> MirFunction {
        MirFunction {
            name: "async_no_await".into(),
            locals: vec![],
            basic_blocks: vec![BasicBlock {
                statements: vec![],
                terminator: Some(Terminator {
                    kind: TerminatorKind::Return,
                    span: Default::default(),
                }),
            }],
            arg_count: 0,
            vararg_idx: None,
            kwarg_idx: None,
            param_names: vec![],
            is_async: true,
        }
    }

    fn make_async_func_with_await() -> MirFunction {
        MirFunction {
            name: "async_with_await".into(),
            locals: vec![
                LocalDecl {
                    ty: Type::Int,
                    name: None,
                    span: Default::default(),
                    is_mut: false,
                    is_owning: false,
                },
                LocalDecl {
                    ty: Type::Int,
                    name: None,
                    span: Default::default(),
                    is_mut: false,
                    is_owning: false,
                },
            ],
            basic_blocks: vec![BasicBlock {
                statements: vec![Statement {
                    kind: StatementKind::Assign(
                        Local(1),
                        crate::mir::Rvalue::Call {
                            func: Operand::Constant(Constant::Function("__olive_await".into())),
                            args: vec![Operand::Copy(Local(0))],
                        },
                    ),
                    span: Default::default(),
                }],
                terminator: Some(Terminator {
                    kind: TerminatorKind::Return,
                    span: Default::default(),
                }),
            }],
            arg_count: 0,
            vararg_idx: None,
            kwarg_idx: None,
            param_names: vec![],
            is_async: true,
        }
    }

    fn make_async_func_goto_structure() -> MirFunction {
        MirFunction {
            name: "async_goto".into(),
            locals: vec![
                LocalDecl {
                    ty: Type::Int,
                    name: None,
                    span: Default::default(),
                    is_mut: false,
                    is_owning: false,
                },
                LocalDecl {
                    ty: Type::Int,
                    name: None,
                    span: Default::default(),
                    is_mut: false,
                    is_owning: false,
                },
            ],
            basic_blocks: vec![
                BasicBlock {
                    statements: vec![],
                    terminator: Some(Terminator {
                        kind: TerminatorKind::Goto {
                            target: BasicBlockId(1),
                        },
                        span: Default::default(),
                    }),
                },
                BasicBlock {
                    statements: vec![Statement {
                        kind: StatementKind::Assign(
                            Local(1),
                            crate::mir::Rvalue::Call {
                                func: Operand::Constant(Constant::Function("__olive_await".into())),
                                args: vec![Operand::Copy(Local(0))],
                            },
                        ),
                        span: Default::default(),
                    }],
                    terminator: Some(Terminator {
                        kind: TerminatorKind::Return,
                        span: Default::default(),
                    }),
                },
            ],
            arg_count: 0,
            vararg_idx: None,
            kwarg_idx: None,
            param_names: vec![],
            is_async: true,
        }
    }

    #[test]
    fn test_analyze_sync_fn_returns_none() {
        let f = make_sync_func();
        assert!(CraneliftCodegen::<cranelift_jit::JITModule>::analyze_async_sm(&f).is_none());
    }

    #[test]
    fn test_analyze_async_no_await_returns_none() {
        let f = make_async_func_no_await();
        assert!(CraneliftCodegen::<cranelift_jit::JITModule>::analyze_async_sm(&f).is_none());
    }

    #[test]
    fn test_analyze_async_with_await_detects_point() {
        let f = make_async_func_with_await();
        let points = CraneliftCodegen::<cranelift_jit::JITModule>::analyze_async_sm(&f);
        assert!(points.is_some());
        let points = points.unwrap();
        assert_eq!(points.len(), 1);
        assert_eq!(points[0].bb_idx, 0);
        assert_eq!(points[0].stmt_idx, 0);
        assert_eq!(points[0].result_local, Local(1));
        assert_eq!(points[0].sub_future_local, Local(0));
    }

    #[test]
    fn test_analyze_async_with_goto_and_await() {
        let f = make_async_func_goto_structure();
        let points = CraneliftCodegen::<cranelift_jit::JITModule>::analyze_async_sm(&f);
        assert!(points.is_some());
        let points = points.unwrap();
        assert_eq!(points.len(), 1);
        assert_eq!(points[0].bb_idx, 1);
    }
}
