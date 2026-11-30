use super::CraneliftCodegen;
use super::translate::{attr_symbol, c_struct_field_info};
use crate::mir::{AggregateKind, Constant, Local, MirFunction, Operand, Rvalue};
use crate::parser::BinOp;
use crate::semantic::types::Type as OliveType;
use cranelift::prelude::*;
use cranelift_module::{DataId, FuncId, Module};
use rustc_hash::{FxHashMap as HashMap, FxHashSet as HashSet};

pub(super) const STR_LITERAL_TAG: i64 = 5;

/// Materialises a tagged Olive string pointer for an interned source location,
/// or a null pointer when no location was recorded for the site.
pub(super) fn loc_value<M: Module>(
    builder: &mut FunctionBuilder,
    module: &mut M,
    loc_id: Option<DataId>,
) -> Value {
    match loc_id {
        Some(id) => {
            let local = module.declare_data_in_func(id, builder.func);
            let ptr = builder.ins().symbol_value(types::I64, local);
            let body = builder
                .ins()
                .iadd_imm(ptr, super::setup::strings::STR_LITERAL_HEADER_BYTES);
            builder.ins().bor_imm(body, STR_LITERAL_TAG)
        }
        None => builder.ins().iconst(types::I64, 0),
    }
}

/// Converts a float-typed Cranelift value to the i64 word every `__olive_*`
/// runtime signature declares for key, needle, and element positions (f64
/// bits for `F64`, zero-extended f32 bits for `F32` -- the same convention
/// `translate_call` applies to typed-call float arguments and the `in`
/// operator applies to needles). Without this the register allocator sees
/// a float value for an integer parameter and aborts compilation.
/// Non-float values pass through unchanged.
/// Boxes a scalar index into the representation `Any`-keyed containers use
/// for stored keys. Typed containers keep raw words, so this runs only when
/// the container's key type is `Any`.
#[allow(clippy::too_many_arguments)]
pub(super) fn box_any_index_key<M: Module>(
    builder: &mut FunctionBuilder,
    module: &mut M,
    func_ids: &HashMap<String, FuncId>,
    func_mir: &MirFunction,
    idx: &Operand,
    int_word: Value,
    float_word: Value,
) -> Value {
    let static_ty = super::imports::operand_static_type(idx, func_mir);
    let ty = super::imports::concrete_ty(&static_ty);
    let (name, arg) = match ty {
        OliveType::Float => ("__olive_box_float", float_word),
        OliveType::F32 => (
            "__olive_box_float",
            builder.ins().fpromote(types::F64, float_word),
        ),
        OliveType::U64 | OliveType::Usize => (
            "__olive_box_u64",
            widen_integer_value(
                builder,
                int_word,
                super::imports::is_unsigned_op(func_mir, idx),
            ),
        ),
        OliveType::Null => {
            let id = func_ids
                .get("__olive_box_null")
                .unwrap_or_else(|| panic!("missing __olive_box_null"));
            let f = module.declare_func_in_func(*id, builder.func);
            let call = builder.ins().call(f, &[]);
            return builder.inst_results(call)[0];
        }
        OliveType::Int
        | OliveType::I8
        | OliveType::I16
        | OliveType::I32
        | OliveType::U8
        | OliveType::U16
        | OliveType::U32
        | OliveType::Bool => ("__olive_box_int", int_word),
        _ => return float_word_for_i64_slot(builder, float_word),
    };
    let id = func_ids
        .get(name)
        .unwrap_or_else(|| panic!("missing {name}"));
    let f = module.declare_func_in_func(*id, builder.func);
    let call = builder.ins().call(f, &[arg]);
    builder.inst_results(call)[0]
}

pub(super) fn float_word_for_i64_slot(builder: &mut FunctionBuilder, val: Value) -> Value {
    match builder.func.dfg.value_type(val) {
        types::F64 => builder.ins().bitcast(types::I64, MemFlags::new(), val),
        types::F32 => {
            let low = builder.ins().bitcast(types::I32, MemFlags::new(), val);
            builder.ins().uextend(types::I64, low)
        }
        _ => val,
    }
}

pub(super) fn integer_cl_type(ty: &OliveType) -> Option<Type> {
    match super::imports::concrete_ty(ty) {
        OliveType::Int
        | OliveType::I8
        | OliveType::I16
        | OliveType::I32
        | OliveType::U8
        | OliveType::U16
        | OliveType::U32
        | OliveType::U64
        | OliveType::Usize
        | OliveType::Bool => Some(super::imports::cl_type(ty)),
        _ => None,
    }
}

pub(super) fn coerce_integer_value(
    builder: &mut FunctionBuilder,
    value: Value,
    target: Type,
    unsigned: bool,
) -> Value {
    let current = builder.func.dfg.value_type(value);
    if current == target {
        return value;
    }
    let rank = |ty: Type| match ty {
        types::I8 => 1u8,
        types::I16 => 2,
        types::I32 => 4,
        types::I64 => 8,
        _ => 0,
    };
    if current == types::I64 && target != types::I64 {
        return builder.ins().ireduce(target, value);
    }
    if target == types::I64 {
        return if unsigned {
            builder.ins().uextend(types::I64, value)
        } else {
            builder.ins().sextend(types::I64, value)
        };
    }
    if rank(current) > rank(target) {
        builder.ins().ireduce(target, value)
    } else if unsigned {
        builder.ins().uextend(target, value)
    } else {
        builder.ins().sextend(target, value)
    }
}

pub(super) fn widen_integer_value(
    builder: &mut FunctionBuilder,
    value: Value,
    unsigned: bool,
) -> Value {
    coerce_integer_value(builder, value, types::I64, unsigned)
}

/// value. Slots hold f64 bits for `Float` and zero-extended f32 bits for
/// `F32` (see `float_word_for_i64_slot`); every other shape passes through
/// untouched so int and pointer slots keep their exact behavior.
pub(super) fn float_value_from_word(
    builder: &mut FunctionBuilder,
    val: Value,
    ty: &OliveType,
) -> Value {
    match super::imports::concrete_ty(ty) {
        OliveType::Float => builder.ins().bitcast(types::F64, MemFlags::new(), val),
        OliveType::F32 => {
            let low = builder.ins().ireduce(types::I32, val);
            builder.ins().bitcast(types::F32, MemFlags::new(), low)
        }
        _ => val,
    }
}

/// Panics with a null-index diagnostic unless `obj` is non-null, then continues
/// in a fresh block. The fault path never returns.
pub(super) fn emit_nil_check<M: Module>(
    builder: &mut FunctionBuilder,
    module: &mut M,
    func_ids: &HashMap<String, FuncId>,
    obj: Value,
    loc: Value,
) {
    let ok = builder.create_block();
    let fail = builder.create_block();
    let nonnull = builder.ins().icmp_imm(IntCC::NotEqual, obj, 0);
    builder.ins().brif(nonnull, ok, &[], fail, &[]);

    builder.seal_block(fail);
    builder.switch_to_block(fail);
    let id = *func_ids
        .get("__olive_nil_index_fail")
        .expect("missing __olive_nil_index_fail");
    let f = module.declare_func_in_func(id, builder.func);
    builder.ins().call(f, &[loc]);
    builder.ins().trap(TrapCode::unwrap_user(1));

    builder.seal_block(ok);
    builder.switch_to_block(ok);
}

/// Panics with an out-of-bounds diagnostic unless `idx` lies in `0..len`, then
/// continues in a fresh block. An unsigned comparison folds the negative-index
/// case into the same check. The fault path never returns.
pub(super) fn emit_bounds_check<M: Module>(
    builder: &mut FunctionBuilder,
    module: &mut M,
    func_ids: &HashMap<String, FuncId>,
    idx: Value,
    len: Value,
    loc: Value,
    unsigned: bool,
) -> Value {
    let ok = builder.create_block();
    let fail = builder.create_block();
    let final_idx = if unsigned {
        idx
    } else {
        // Negative indices wrap for signed Olive indices: idx < 0 ? idx + len : idx
        let is_neg = builder.ins().icmp_imm(IntCC::SignedLessThan, idx, 0);
        let wrapped = builder.ins().iadd(idx, len);
        builder.ins().select(is_neg, wrapped, idx)
    };
    let in_bounds = builder.ins().icmp(IntCC::UnsignedLessThan, final_idx, len);
    builder.ins().brif(in_bounds, ok, &[], fail, &[]);

    builder.seal_block(fail);
    builder.switch_to_block(fail);
    let id = *func_ids
        .get(if unsigned {
            "__olive_bounds_fail_unsigned"
        } else {
            "__olive_bounds_fail"
        })
        .expect("missing bounds failure helper");
    let f = module.declare_func_in_func(id, builder.func);
    let diagnostic_idx = widen_integer_value(builder, idx, unsigned);
    builder.ins().call(f, &[diagnostic_idx, len, loc]);
    builder.ins().trap(TrapCode::unwrap_user(1));

    builder.seal_block(ok);
    builder.switch_to_block(ok);
    final_idx
}

/// Panics with a divide-by-zero diagnostic when an integer `/` or `%` has a
/// zero divisor, then continues in a fresh block. `is_mod` selects the message.
/// The fault path never returns.
pub(super) fn emit_div_zero_check<M: Module>(
    builder: &mut FunctionBuilder,
    module: &mut M,
    func_ids: &HashMap<String, FuncId>,
    divisor: Value,
    is_mod: bool,
    loc: Value,
) {
    let ok = builder.create_block();
    let fail = builder.create_block();
    let divisor_type = builder.func.dfg.value_type(divisor);
    let zero = builder.ins().iconst(divisor_type, 0);
    let nonzero = builder.ins().icmp(IntCC::NotEqual, divisor, zero);
    builder.ins().brif(nonzero, ok, &[], fail, &[]);

    builder.seal_block(fail);
    builder.switch_to_block(fail);
    let id = *func_ids
        .get("__olive_div_zero_fail")
        .expect("missing __olive_div_zero_fail");
    let f = module.declare_func_in_func(id, builder.func);
    let flag = builder.ins().iconst(types::I64, is_mod as i64);
    builder.ins().call(f, &[flag, loc]);
    builder.ins().trap(TrapCode::unwrap_user(1));

    builder.seal_block(ok);
    builder.switch_to_block(ok);
}

/// `kind` values passed to `__olive_overflow_fail`, matching its match arms.
pub(super) const OVERFLOW_ADD: i64 = 0;
pub(super) const OVERFLOW_SUB: i64 = 1;
pub(super) const OVERFLOW_MUL: i64 = 2;
pub(super) const OVERFLOW_ADD_U: i64 = 3;
pub(super) const OVERFLOW_SUB_U: i64 = 4;
pub(super) const OVERFLOW_MUL_U: i64 = 5;
pub(super) const OVERFLOW_DIV_MIN: i64 = 6;
pub(super) const OVERFLOW_MOD_MIN: i64 = 7;

/// Emits `+`/`-`/`*` via Cranelift's overflow-flagged instructions and faults
/// through `__olive_overflow_fail` on the carry/overflow flag instead of
/// silently wrapping. `kind` selects add/sub/mul and signed/unsigned for both
/// the instruction and the fault message.
pub(super) fn emit_checked_arith<M: Module>(
    builder: &mut FunctionBuilder,
    module: &mut M,
    func_ids: &HashMap<String, FuncId>,
    kind: i64,
    l: Value,
    r: Value,
    loc: Value,
) -> Value {
    let (result, overflowed_flag) = match kind {
        OVERFLOW_ADD => builder.ins().sadd_overflow(l, r),
        OVERFLOW_SUB => builder.ins().ssub_overflow(l, r),
        OVERFLOW_MUL => builder.ins().smul_overflow(l, r),
        OVERFLOW_ADD_U => builder.ins().uadd_overflow(l, r),
        OVERFLOW_SUB_U => builder.ins().usub_overflow(l, r),
        OVERFLOW_MUL_U => builder.ins().umul_overflow(l, r),
        _ => unreachable!("emit_checked_arith: not an add/sub/mul kind: {kind}"),
    };

    let ok = builder.create_block();
    let fail = builder.create_block();
    let overflowed = builder.ins().icmp_imm(IntCC::NotEqual, overflowed_flag, 0);
    builder.ins().brif(overflowed, fail, &[], ok, &[]);

    builder.seal_block(fail);
    builder.switch_to_block(fail);
    let id = *func_ids
        .get("__olive_overflow_fail")
        .expect("missing __olive_overflow_fail");
    let f = module.declare_func_in_func(id, builder.func);
    let kind_val = builder.ins().iconst(types::I64, kind);
    let unsigned = matches!(kind, OVERFLOW_ADD_U | OVERFLOW_SUB_U | OVERFLOW_MUL_U);
    let diagnostic_l = widen_integer_value(builder, l, unsigned);
    let diagnostic_r = widen_integer_value(builder, r, unsigned);
    builder
        .ins()
        .call(f, &[kind_val, diagnostic_l, diagnostic_r, loc]);
    builder.ins().trap(TrapCode::unwrap_user(1));

    builder.seal_block(ok);
    builder.switch_to_block(ok);
    result
}

/// Panics with an overflow diagnostic when a signed `/` or `%` is the one
/// combination that overflows instead of trapping cleanly in hardware:
/// `i64::MIN / -1` (and `% -1`, which computes the same quotient internally).
/// `kind` is `OVERFLOW_DIV_MIN` or `OVERFLOW_MOD_MIN`, selecting the message.
/// Must run before `emit_div_zero_check`'s ok block so both corners are
/// covered without executing `sdiv`/`srem` on the trapping inputs.
pub(super) fn emit_signed_div_overflow_check<M: Module>(
    builder: &mut FunctionBuilder,
    module: &mut M,
    func_ids: &HashMap<String, FuncId>,
    kind: i64,
    dividend: Value,
    divisor: Value,
    loc: Value,
) {
    let ok = builder.create_block();
    let fail = builder.create_block();
    let int_type = builder.func.dfg.value_type(dividend);
    let min = match int_type {
        types::I8 => i8::MIN as i64,
        types::I16 => i16::MIN as i64,
        types::I32 => i32::MIN as i64,
        _ => i64::MIN,
    };
    let min_value = builder.ins().iconst(int_type, min);
    let minus_one = builder.ins().iconst(int_type, -1);
    let is_min = builder.ins().icmp(IntCC::Equal, dividend, min_value);
    let is_neg_one = builder.ins().icmp(IntCC::Equal, divisor, minus_one);
    let both = builder.ins().band(is_min, is_neg_one);
    builder.ins().brif(both, fail, &[], ok, &[]);

    builder.seal_block(fail);
    builder.switch_to_block(fail);
    let id = *func_ids
        .get("__olive_overflow_fail")
        .expect("missing __olive_overflow_fail");
    let f = module.declare_func_in_func(id, builder.func);
    let kind_val = builder.ins().iconst(types::I64, kind);
    let diagnostic_dividend = widen_integer_value(builder, dividend, false);
    let diagnostic_divisor = widen_integer_value(builder, divisor, false);
    builder
        .ins()
        .call(f, &[kind_val, diagnostic_dividend, diagnostic_divisor, loc]);
    builder.ins().trap(TrapCode::unwrap_user(1));

    builder.seal_block(ok);
    builder.switch_to_block(ok);
}

fn load_and_extend(
    builder: &mut FunctionBuilder,
    ptr: Value,
    offset: i32,
    ty_name: &str,
    bits: Option<(u8, u8)>,
) -> Value {
    if let Some((bit_off, bit_count)) = bits {
        let word_ty = super::ffi_cl_type(ty_name);
        let word = builder
            .ins()
            .load(word_ty, MemFlags::trusted(), ptr, offset);

        let unsigned = matches!(ty_name, "u8" | "u16" | "u32" | "u64" | "bool");
        let extended = if word_ty == types::I64 {
            word
        } else if unsigned {
            builder.ins().uextend(types::I64, word)
        } else {
            builder.ins().sextend(types::I64, word)
        };

        let shifted = if bit_off > 0 {
            builder.ins().ushr_imm(extended, bit_off as i64)
        } else {
            extended
        };
        let mask = if bit_count == 64 {
            i64::MAX
        } else {
            (1i64 << bit_count) - 1
        };
        let masked = builder.ins().band_imm(shifted, mask);
        if unsigned {
            return masked;
        }

        let shift = (64 - bit_count) as i64;
        let shl = builder.ins().ishl_imm(masked, shift);
        builder.ins().sshr_imm(shl, shift)
    } else {
        let cl_ty = super::ffi_cl_type(ty_name);
        let raw = builder.ins().load(cl_ty, MemFlags::trusted(), ptr, offset);
        if cl_ty == types::I64 || cl_ty == types::F64 || cl_ty == types::F32 {
            return raw;
        }
        let unsigned = matches!(ty_name, "u8" | "u16" | "u32" | "u64" | "bool");
        if unsigned {
            builder.ins().uextend(types::I64, raw)
        } else {
            builder.ins().sextend(types::I64, raw)
        }
    }
}

impl<M: Module> CraneliftCodegen<M> {
    #[allow(clippy::too_many_arguments)]
    pub(super) fn translate_rvalue(
        func_mir: &MirFunction,
        module: &mut M,
        func_ids: &HashMap<String, FuncId>,
        string_ids: &HashMap<String, DataId>,
        struct_fields: &HashMap<String, Vec<String>>,
        field_types: &HashMap<(String, String), crate::semantic::types::Type>,
        enum_defs: &HashMap<String, Vec<(String, Vec<crate::semantic::types::Type>)>>,
        c_struct_offsets: &HashMap<String, Vec<super::FfiStructFieldLayout>>,
        c_struct_sizes: &HashMap<String, i64>,
        ffi_vararg_ptrs: &HashMap<String, *const u8>,
        ffi_vararg_ids: &std::collections::HashSet<String>,
        ffi_entries: &[super::FfiFnEntry],
        dispatch_ids: &HashMap<String, DataId>,
        any_add_site_ids: &[DataId],
        any_add_site_cursor: &mut usize,
        specialize_sites: &HashSet<usize>,
        builder: &mut FunctionBuilder,
        rval: &Rvalue,
        vars: &HashMap<Local, Variable>,
        loc_id: Option<DataId>,
        reuse_target: Option<(Local, Value, bool)>,
        dest_ty: &OliveType,
        checked: bool,
    ) -> Value {
        let is_reusable = match rval {
            Rvalue::Aggregate(kind, _) => !matches!(kind, AggregateKind::FatPtr),
            _ => false,
        };
        if let Some((reuse_local, reuse_val, _)) = reuse_target
            && !is_reusable
        {
            let ty = &func_mir.locals[reuse_local.0].ty;
            if let Some(desc_ty) = super::imports::drop_descriptor_type(ty, struct_fields) {
                let desc =
                    super::imports::type_descriptor(desc_ty, struct_fields, field_types, enum_defs);
                let data_id = *string_ids.get(&desc).unwrap();
                let desc_ptr = super::setup::strings::literal_body(builder, module, data_id);
                let free_id = func_ids["__olive_free_typed"];
                let local_func = module.declare_func_in_func(free_id, builder.func);
                builder.ins().call(local_func, &[reuse_val, desc_ptr]);
            }
        }
        match rval {
            Rvalue::Use(op) => {
                Self::translate_operand(builder, op, vars, string_ids, module, func_ids)
            }
            Rvalue::GenOf(op) => {
                let v = Self::translate_operand(builder, op, vars, string_ids, module, func_ids);
                let is_str = matches!(
                    op,
                    Operand::Copy(l) | Operand::Move(l)
                        if crate::mir::optimizations::gencheck::str_backed(&func_mir.locals[l.0].ty)
                );
                if is_str {
                    let id = func_ids
                        .get("__olive_str_gen_of")
                        .expect("missing __olive_str_gen_of");
                    let local_func = module.declare_func_in_func(*id, builder.func);
                    let inst = builder.ins().call(local_func, &[v]);
                    return builder.inst_results(inst)[0];
                }
                let is_struct = matches!(
                    op,
                    Operand::Copy(l) | Operand::Move(l)
                        if crate::mir::optimizations::gencheck::struct_backed(&func_mir.locals[l.0].ty)
                );
                if is_struct {
                    let id = func_ids
                        .get("__olive_struct_gen_of")
                        .expect("missing __olive_struct_gen_of");
                    let local_func = module.declare_func_in_func(*id, builder.func);
                    let inst = builder.ins().call(local_func, &[v]);
                    return builder.inst_results(inst)[0];
                }
                // Branchless null guard: a null borrow reads a scratch slot;
                // the check that consumes the word skips null anyway.
                let slot = builder.create_sized_stack_slot(StackSlotData::new(
                    StackSlotKind::ExplicitSlot,
                    8,
                    3,
                ));
                let scratch = builder.ins().stack_addr(types::I64, slot, 0);
                let header = builder.ins().iadd_imm(v, -8);
                let is_null = builder.ins().icmp_imm(IntCC::Equal, v, 0);
                let addr = builder.ins().select(is_null, scratch, header);
                builder.ins().load(types::I64, MemFlags::trusted(), addr, 0)
            }
            Rvalue::Call { func, args } => Self::translate_call(
                func_mir,
                module,
                func_ids,
                string_ids,
                struct_fields,
                field_types,
                enum_defs,
                c_struct_offsets,
                c_struct_sizes,
                ffi_vararg_ptrs,
                ffi_vararg_ids,
                ffi_entries,
                dispatch_ids,
                builder,
                vars,
                func,
                args,
                dest_ty,
            ),
            Rvalue::BinaryOp(op, lhs, rhs) => Self::translate_binop(
                func_mir,
                module,
                func_ids,
                string_ids,
                struct_fields,
                field_types,
                enum_defs,
                any_add_site_ids,
                any_add_site_cursor,
                specialize_sites,
                builder,
                vars,
                op,
                lhs,
                rhs,
                loc_id,
                checked,
            ),
            Rvalue::UnaryOp(op, operand) => {
                let operand_ty = match operand {
                    crate::mir::Operand::Copy(l) | crate::mir::Operand::Move(l) => {
                        func_mir.locals[l.0].ty.clone()
                    }
                    _ => crate::semantic::types::Type::Any,
                };
                Self::translate_unaryop(
                    builder,
                    vars,
                    string_ids,
                    module,
                    func_ids,
                    op,
                    operand,
                    &operand_ty,
                )
            }
            Rvalue::Ref(local) | Rvalue::MutRef(local) => {
                let var = vars.get(local).unwrap();
                builder.use_var(*var)
            }
            Rvalue::GetAttr(obj, attr) => {
                let loc = loc_value(builder, module, loc_id);
                if let Operand::Copy(loc) | Operand::Move(loc) = obj {
                    let obj_ty = super::imports::concrete_ty(&func_mir.locals[loc.0].ty);
                    if let OliveType::Struct(struct_name, _, _) = obj_ty {
                        if let Some((offset, ty_name, bits)) =
                            c_struct_field_info(c_struct_offsets, struct_name, attr)
                        {
                            let o = Self::translate_operand(
                                builder, obj, vars, string_ids, module, func_ids,
                            );
                            return load_and_extend(builder, o, offset, ty_name, bits);
                        }
                        if let Some(fields) = struct_fields.get(struct_name.as_str())
                            && let Some(idx) = fields.iter().position(|f| f == attr)
                        {
                            let offset = 8 + (idx as i32) * 8;
                            let o = Self::translate_operand(
                                builder, obj, vars, string_ids, module, func_ids,
                            );
                            let word =
                                builder
                                    .ins()
                                    .load(types::I64, MemFlags::trusted(), o, offset);
                            // Struct slots are 64-bit words holding canonical
                            // float bits for float fields (see
                            // `float_word_for_i64_slot`); reinterpret them
                            // instead of the numeric conversion the `Assign`
                            // fixup would apply to the raw word.
                            if let Some(field_ty) =
                                field_types.get(&(struct_name.clone(), attr.clone()))
                            {
                                return float_value_from_word(builder, word, field_ty);
                            }
                            return word;
                        }
                    }
                    if matches!(obj_ty, OliveType::PyObject) {
                        let o = Self::translate_operand(
                            builder, obj, vars, string_ids, module, func_ids,
                        );
                        let attr_val = attr_symbol(builder, module, string_ids, attr);
                        let get_id = func_ids
                            .get("__olive_py_getattr")
                            .expect("missing __olive_py_getattr");
                        let local_func = module.declare_func_in_func(*get_id, builder.func);
                        let inst = builder.ins().call(local_func, &[o, attr_val]);
                        return builder.inst_results(inst)[0];
                    }
                }
                let o = Self::translate_operand(builder, obj, vars, string_ids, module, func_ids);
                let attr_val = attr_symbol(builder, module, string_ids, attr);

                // Dynamically-typed objects dispatch by representation: an
                // erased struct carries its descriptor in a box (member read
                // walks it), a dict reads by key, and anything else faults
                // instead of misreading the word as a map.
                let get_id = func_ids
                    .get("__olive_any_getattr")
                    .expect("missing __olive_any_getattr");
                let local_func = module.declare_func_in_func(*get_id, builder.func);
                let inst = builder.ins().call(local_func, &[o, attr_val, loc]);
                builder.inst_results(inst)[0]
            }
            Rvalue::GetTag(obj) => {
                let o = Self::translate_operand(builder, obj, vars, string_ids, module, func_ids);
                let tag_id = func_ids
                    .get("__olive_enum_tag")
                    .expect("missing __olive_enum_tag");
                let local_func = module.declare_func_in_func(*tag_id, builder.func);
                let inst = builder.ins().call(local_func, &[o]);
                builder.inst_results(inst)[0]
            }
            Rvalue::GetTypeId(obj) => {
                let o = Self::translate_operand(builder, obj, vars, string_ids, module, func_ids);
                let fn_id = func_ids
                    .get("__olive_enum_type_id")
                    .expect("missing __olive_enum_type_id");
                let local_func = module.declare_func_in_func(*fn_id, builder.func);
                let inst = builder.ins().call(local_func, &[o]);
                builder.inst_results(inst)[0]
            }
            Rvalue::GetIndex(obj, idx, unchecked) => {
                let unchecked = *unchecked;
                let ty = match obj {
                    Operand::Copy(loc) | Operand::Move(loc) => &func_mir.locals[loc.0].ty,
                    Operand::Constant(Constant::Str(_)) => &OliveType::Str,
                    _ => &OliveType::Any,
                };
                let ty = super::imports::concrete_ty(ty);

                let o = Self::translate_operand(builder, obj, vars, string_ids, module, func_ids);
                let i = Self::translate_operand(builder, idx, vars, string_ids, module, func_ids);
                let index_word =
                    if integer_cl_type(&super::imports::operand_static_type(idx, func_mir))
                        .is_some()
                    {
                        widen_integer_value(
                            builder,
                            i,
                            super::imports::is_unsigned_op(func_mir, idx),
                        )
                    } else {
                        i
                    };
                // Dict keys and `Any` index words are always 64-bit runtime
                // words; a float key arrives as F64/F32 and must be bitcast
                // first or the register allocator aborts. List/tuple/bytes
                // indices stay raw: the checker rejects non-int index types
                // there, so float values cannot reach those arms.
                let ikey = float_word_for_i64_slot(builder, index_word);
                let loc = loc_value(builder, module, loc_id);

                match ty {
                    OliveType::PyObject => {
                        let (key, key_owned) = if super::imports::is_unsigned_op(func_mir, idx) {
                            let key_id = func_ids
                                .get("__olive_py_from_u64")
                                .expect("missing __olive_py_from_u64");
                            let local_key = module.declare_func_in_func(*key_id, builder.func);
                            let inst = builder.ins().call(local_key, &[index_word]);
                            (builder.inst_results(inst)[0], true)
                        } else {
                            (i, false)
                        };
                        let get_id = func_ids
                            .get("__olive_py_getitem")
                            .expect("missing __olive_py_getitem");
                        let local_func = module.declare_func_in_func(*get_id, builder.func);
                        let inst = builder.ins().call(local_func, &[o, key]);
                        let value = builder.inst_results(inst)[0];
                        if key_owned {
                            let decref_id = func_ids
                                .get("__olive_py_decref")
                                .expect("missing __olive_py_decref");
                            let local_decref =
                                module.declare_func_in_func(*decref_id, builder.func);
                            builder.ins().call(local_decref, &[key]);
                        }
                        value
                    }
                    OliveType::Enum(_, _) => {
                        let get_id = func_ids
                            .get("__olive_enum_get")
                            .expect("missing __olive_enum_get");
                        let local_func = module.declare_func_in_func(*get_id, builder.func);
                        let inst = builder.ins().call(local_func, &[o, index_word]);
                        builder.inst_results(inst)[0]
                    }
                    OliveType::Dict(k, val_ty) if super::imports::needs_key_descriptor(k) => {
                        let desc = super::imports::type_descriptor(
                            k,
                            struct_fields,
                            field_types,
                            enum_defs,
                        );
                        let data_id = *string_ids
                            .get(&desc)
                            .expect("dict key descriptor not interned during collection");
                        let desc_ptr =
                            super::setup::strings::literal_body(builder, module, data_id);
                        let get_id = func_ids
                            .get("__olive_obj_get_checked_typed")
                            .expect("missing __olive_obj_get_checked_typed");
                        let local_func = module.declare_func_in_func(*get_id, builder.func);
                        let inst = builder.ins().call(local_func, &[o, ikey, loc, desc_ptr]);
                        let word = builder.inst_results(inst)[0];
                        float_value_from_word(builder, word, val_ty)
                    }
                    OliveType::Dict(k, val_ty) => {
                        // `Any`-keyed dicts stay untyped: normalized keys hash
                        // identically under the heuristic at store, lookup,
                        // and growth rehash. Concrete-keyed dicts keep their
                        // descriptor path above; lists, tuples, and bytes
                        // never reach here with a float index.
                        let idx_static = super::imports::operand_static_type(idx, func_mir);
                        let idx_ty = super::imports::concrete_ty(&idx_static);
                        let any_keyed = matches!(super::imports::concrete_ty(k), OliveType::Any);
                        if !any_keyed && super::imports::scalar_needs_key_descriptor(idx_ty) {
                            let desc = super::imports::type_descriptor(
                                idx_ty,
                                struct_fields,
                                field_types,
                                enum_defs,
                            );
                            let data_id = *string_ids.get(&desc).expect(
                                "any-keyed dict index descriptor not interned during collection",
                            );
                            let desc_ptr =
                                super::setup::strings::literal_body(builder, module, data_id);
                            let get_id = func_ids
                                .get("__olive_obj_get_checked_typed")
                                .expect("missing __olive_obj_get_checked_typed");
                            let local_func = module.declare_func_in_func(*get_id, builder.func);
                            let inst = builder.ins().call(local_func, &[o, ikey, loc, desc_ptr]);
                            let word = builder.inst_results(inst)[0];
                            float_value_from_word(builder, word, val_ty)
                        } else {
                            let key = box_any_index_key(
                                builder, module, func_ids, func_mir, idx, index_word, i,
                            );
                            let get_id = func_ids
                                .get("__olive_obj_get_checked")
                                .expect("missing __olive_obj_get_checked");
                            let local_func = module.declare_func_in_func(*get_id, builder.func);
                            let inst = builder.ins().call(local_func, &[o, key, loc]);
                            let word = builder.inst_results(inst)[0];
                            float_value_from_word(builder, word, val_ty)
                        }
                    }
                    OliveType::Struct(_, _, _) => {
                        let get_id = func_ids
                            .get("__olive_obj_get_checked")
                            .expect("missing __olive_obj_get_checked");
                        let local_func = module.declare_func_in_func(*get_id, builder.func);
                        let inst = builder.ins().call(local_func, &[o, ikey, loc]);
                        builder.inst_results(inst)[0]
                    }
                    OliveType::Any => {
                        // Runtime-kind containers store normalized `Any`
                        // keys, so lookups must use the boxed word without
                        // a static scalar descriptor.
                        let key = box_any_index_key(
                            builder, module, func_ids, func_mir, idx, index_word, i,
                        );
                        let get_id = func_ids
                            .get("__olive_get_index_any")
                            .expect("missing __olive_get_index_any");
                        let local_func = module.declare_func_in_func(*get_id, builder.func);
                        let inst = builder.ins().call(local_func, &[o, key, loc]);
                        builder.inst_results(inst)[0]
                    }
                    OliveType::Str => {
                        emit_nil_check(builder, module, func_ids, o, loc);
                        let get_id = func_ids
                            .get("__olive_str_get_checked")
                            .expect("missing __olive_str_get_checked");
                        let local_func = module.declare_func_in_func(*get_id, builder.func);
                        let inst = builder.ins().call(local_func, &[o, index_word, loc]);
                        builder.inst_results(inst)[0]
                    }
                    OliveType::List(elem_ty) => {
                        emit_nil_check(builder, module, func_ids, o, loc);
                        let len = builder.ins().load(
                            types::I64,
                            MemFlags::trusted().with_readonly(),
                            o,
                            24,
                        );
                        let index_unsigned = super::imports::is_unsigned_op(func_mir, idx);
                        let idx = if !unchecked {
                            emit_bounds_check(
                                builder,
                                module,
                                func_ids,
                                i,
                                len,
                                loc,
                                index_unsigned,
                            )
                        } else {
                            i
                        };
                        let idx = widen_integer_value(builder, idx, index_unsigned);
                        let data_ptr = builder.ins().load(
                            types::I64,
                            MemFlags::trusted().with_readonly(),
                            o,
                            8,
                        );
                        let offset = builder.ins().imul_imm(idx, 8);
                        let addr = builder.ins().iadd(data_ptr, offset);
                        let word = builder.ins().load(types::I64, MemFlags::trusted(), addr, 0);
                        float_value_from_word(builder, word, elem_ty)
                    }
                    OliveType::Tuple(_) | OliveType::Set(_) => {
                        emit_nil_check(builder, module, func_ids, o, loc);
                        let len = builder.ins().load(
                            types::I64,
                            MemFlags::trusted().with_readonly(),
                            o,
                            24,
                        );
                        let index_unsigned = super::imports::is_unsigned_op(func_mir, idx);
                        let idx = if !unchecked {
                            emit_bounds_check(
                                builder,
                                module,
                                func_ids,
                                i,
                                len,
                                loc,
                                index_unsigned,
                            )
                        } else {
                            i
                        };
                        let idx = widen_integer_value(builder, idx, index_unsigned);
                        let data_ptr = builder.ins().load(
                            types::I64,
                            MemFlags::trusted().with_readonly(),
                            o,
                            8,
                        );
                        let offset = builder.ins().imul_imm(idx, 8);
                        let addr = builder.ins().iadd(data_ptr, offset);
                        builder.ins().load(types::I64, MemFlags::trusted(), addr, 0)
                    }
                    OliveType::Bytes => {
                        emit_nil_check(builder, module, func_ids, o, loc);
                        let len = builder.ins().load(
                            types::I64,
                            MemFlags::trusted().with_readonly(),
                            o,
                            16,
                        );
                        let index_unsigned = super::imports::is_unsigned_op(func_mir, idx);
                        let idx = if !unchecked {
                            emit_bounds_check(
                                builder,
                                module,
                                func_ids,
                                i,
                                len,
                                loc,
                                index_unsigned,
                            )
                        } else {
                            i
                        };
                        let idx = widen_integer_value(builder, idx, index_unsigned);
                        let data_ptr = builder.ins().load(
                            types::I64,
                            MemFlags::trusted().with_readonly(),
                            o,
                            8,
                        );
                        let addr = builder.ins().iadd(data_ptr, idx);
                        let byte = builder.ins().load(types::I8, MemFlags::trusted(), addr, 0);
                        builder.ins().uextend(types::I64, byte)
                    }
                    _ => {
                        let get_id = func_ids
                            .get("__olive_get_index_any")
                            .expect("missing __olive_get_index_any");
                        let local_func = module.declare_func_in_func(*get_id, builder.func);
                        let inst = builder.ins().call(local_func, &[o, ikey, loc]);
                        builder.inst_results(inst)[0]
                    }
                }
            }
            Rvalue::Cast(op, ty) => {
                let val = Self::translate_operand(builder, op, vars, string_ids, module, func_ids);
                let current_ty = builder.func.dfg.value_type(val);
                let target_cl_ty = match ty {
                    OliveType::F32 => types::F32,
                    OliveType::Float => types::F64,
                    _ => types::I64,
                };

                // A struct member narrowed back out of a multi-member union
                // was boxed at the coercion site (see `coerce`'s union arm);
                // peel the box to hand back the raw struct pointer. The box
                // itself still belongs to the union local and drops there.
                if matches!(ty, OliveType::Struct(_, _, _)) {
                    let src_is_boxed_union = match op {
                        Operand::Copy(l) | Operand::Move(l) => {
                            matches!(&func_mir.locals[l.0].ty, OliveType::Union(members)
                                if members.iter().filter(|m| !matches!(m, OliveType::Null)).count() > 1)
                        }
                        _ => false,
                    };
                    if src_is_boxed_union {
                        let id = func_ids
                            .get("__olive_struct_unbox")
                            .expect("missing __olive_struct_unbox");
                        let local_func = module.declare_func_in_func(*id, builder.func);
                        let inst = builder.ins().call(local_func, &[val]);
                        return builder.inst_results(inst)[0];
                    }
                }

                // An `Any` source arrives boxed (see `box_into_any`): peel to
                // the runtime scalar first, or the boxed word reads as a huge
                // integer, a garbage float, or (for strings) a wild pointer.
                // Each target reuses its builtin's own runtime so `v as i32`
                // agrees with `int(v)` exactly.
                let src_is_any = match op {
                    Operand::Copy(l) | Operand::Move(l) => {
                        matches!(&func_mir.locals[l.0].ty, OliveType::Any)
                    }
                    _ => false,
                };
                let mut val = val;
                let mut current_ty = current_ty;
                if src_is_any {
                    let is_int_target = matches!(
                        ty,
                        OliveType::Int
                            | OliveType::I8
                            | OliveType::I16
                            | OliveType::I32
                            | OliveType::U8
                            | OliveType::U16
                            | OliveType::U32
                            | OliveType::U64
                            | OliveType::Usize
                    );
                    let is_float_target = matches!(ty, OliveType::Float | OliveType::F32);
                    if is_int_target {
                        let id = func_ids
                            .get("__olive_unbox_int")
                            .expect("missing __olive_unbox_int");
                        let local_func = module.declare_func_in_func(*id, builder.func);
                        let inst = builder.ins().call(local_func, &[val]);
                        val = builder.inst_results(inst)[0];
                        current_ty = types::I64;
                    } else if is_float_target {
                        let id = func_ids
                            .get("__olive_unbox_float")
                            .expect("missing __olive_unbox_float");
                        let local_func = module.declare_func_in_func(*id, builder.func);
                        let inst = builder.ins().call(local_func, &[val]);
                        val = builder.inst_results(inst)[0];
                        current_ty = types::F64;
                    } else if *ty == OliveType::Str {
                        let id = func_ids
                            .get("__olive_any_to_str")
                            .expect("missing __olive_any_to_str");
                        let local_func = module.declare_func_in_func(*id, builder.func);
                        let inst = builder.ins().call(local_func, &[val]);
                        return builder.inst_results(inst)[0];
                    }
                }

                // Narrowing `T | None` to its non-null member `T` reuses this
                // same `Rvalue::Cast` shape (`data.rs`'s flow-narrowed read),
                // but means something different from a real `as` cast: a
                // scalar union has no boxed representation (raw sentinel,
                // see `narrow_tests.rs`), so its payload word already holds
                // `T`'s own bits and narrowing must reinterpret them, not
                // numerically convert -- `fcvt_from_sint` on a `float |
                // None` union's raw word would read the bit pattern of a
                // float as if it were an integer count.
                let src_is_scalar_union = match op {
                    Operand::Copy(l) | Operand::Move(l) => {
                        matches!(&func_mir.locals[l.0].ty, OliveType::Union(members)
                            if members.iter().any(|m| m == ty))
                    }
                    _ => false,
                };
                if src_is_scalar_union && current_ty != target_cl_ty {
                    // A union's raw payload word is always I64 (`cl_type`
                    // maps every `Union` to it); only a `float | None` (64
                    // bits, direct bitcast) or `f32 | None` (narrow first)
                    // member ever disagrees with that width.
                    return if target_cl_ty == types::F64 {
                        builder.ins().bitcast(types::F64, MemFlags::new(), val)
                    } else {
                        let low = builder.ins().ireduce(types::I32, val);
                        builder.ins().bitcast(types::F32, MemFlags::new(), low)
                    };
                }

                // Scalar-to-str: int/float/bool formatted as string.
                if *ty == OliveType::Str {
                    let src_is_int = match op {
                        crate::mir::Operand::Copy(l) | crate::mir::Operand::Move(l) => {
                            matches!(
                                func_mir.locals[l.0].ty,
                                OliveType::Int
                                    | OliveType::I8
                                    | OliveType::I16
                                    | OliveType::I32
                                    | OliveType::U8
                                    | OliveType::U16
                                    | OliveType::U32
                                    | OliveType::U64
                                    | OliveType::Usize
                            )
                        }
                        _ => false,
                    };
                    let src_is_float = match op {
                        crate::mir::Operand::Copy(l) | crate::mir::Operand::Move(l) => {
                            matches!(func_mir.locals[l.0].ty, OliveType::Float | OliveType::F32)
                        }
                        _ => false,
                    };
                    let src_is_bool = match op {
                        crate::mir::Operand::Copy(l) | crate::mir::Operand::Move(l) => {
                            func_mir.locals[l.0].ty == OliveType::Bool
                        }
                        _ => false,
                    };
                    if src_is_int {
                        let id = func_ids.get("__olive_str").expect("missing __olive_str");
                        let f = module.declare_func_in_func(*id, builder.func);
                        let inst = builder.ins().call(f, &[val]);
                        return builder.inst_results(inst)[0];
                    }
                    if src_is_float {
                        let id = func_ids
                            .get("__olive_float_to_str")
                            .expect("missing __olive_float_to_str");
                        let f = module.declare_func_in_func(*id, builder.func);
                        let inst = builder.ins().call(f, &[val]);
                        return builder.inst_results(inst)[0];
                    }
                    if src_is_bool {
                        let id = func_ids
                            .get("__olive_bool_to_str")
                            .expect("missing __olive_bool_to_str");
                        let f = module.declare_func_in_func(*id, builder.func);
                        let inst = builder.ins().call(f, &[val]);
                        return builder.inst_results(inst)[0];
                    }
                }

                let src_is_pyobj = match op {
                    crate::mir::Operand::Copy(l) | crate::mir::Operand::Move(l) => {
                        matches!(func_mir.locals[l.0].ty, OliveType::PyObject)
                    }
                    _ => false,
                };

                if src_is_pyobj
                    && target_cl_ty == types::I64
                    && !matches!(ty, OliveType::PyObject | OliveType::Float | OliveType::F32)
                {
                    let to_int_id = func_ids
                        .get("__olive_py_to_int")
                        .expect("missing __olive_py_to_int");
                    let local_func = module.declare_func_in_func(*to_int_id, builder.func);
                    let inst = builder.ins().call(local_func, &[val]);
                    builder.inst_results(inst)[0]
                } else if current_ty == target_cl_ty {
                    val
                } else if current_ty.is_float() && target_cl_ty.is_float() {
                    if current_ty == types::F64 {
                        builder.ins().fdemote(target_cl_ty, val)
                    } else {
                        builder.ins().fpromote(target_cl_ty, val)
                    }
                } else if current_ty.is_int() && target_cl_ty.is_float() {
                    if src_is_pyobj {
                        let float_id = func_ids
                            .get("__olive_py_to_float")
                            .expect("missing __olive_py_to_float");
                        let local_func = module.declare_func_in_func(*float_id, builder.func);
                        let inst = builder.ins().call(local_func, &[val]);
                        let f64_val = builder.inst_results(inst)[0];
                        if target_cl_ty == types::F32 {
                            builder.ins().fdemote(types::F32, f64_val)
                        } else {
                            f64_val
                        }
                    } else {
                        let source_static = super::imports::operand_static_type(op, func_mir);
                        let source_ty = super::imports::concrete_ty(&source_static);
                        let unsigned = matches!(
                            source_ty,
                            OliveType::U8
                                | OliveType::U16
                                | OliveType::U32
                                | OliveType::U64
                                | OliveType::Usize
                        );
                        if unsigned {
                            builder.ins().fcvt_from_uint(target_cl_ty, val)
                        } else {
                            builder.ins().fcvt_from_sint(target_cl_ty, val)
                        }
                    }
                } else if current_ty.is_float() && target_cl_ty.is_int() {
                    let unsigned = matches!(
                        ty,
                        OliveType::U8
                            | OliveType::U16
                            | OliveType::U32
                            | OliveType::U64
                            | OliveType::Usize
                    );
                    if unsigned {
                        builder.ins().fcvt_to_uint(target_cl_ty, val)
                    } else {
                        builder.ins().fcvt_to_sint(target_cl_ty, val)
                    }
                } else if current_ty.is_int() && target_cl_ty.is_int() {
                    if current_ty.bits() < target_cl_ty.bits() {
                        let src_signed = match op {
                            crate::mir::Operand::Copy(l) | crate::mir::Operand::Move(l) => {
                                matches!(
                                    func_mir.locals[l.0].ty,
                                    OliveType::Int
                                        | OliveType::I32
                                        | OliveType::I16
                                        | OliveType::I8
                                )
                            }
                            crate::mir::Operand::Constant(crate::mir::Constant::Int(_)) => true,
                            _ => true,
                        };
                        if src_signed {
                            builder.ins().sextend(target_cl_ty, val)
                        } else {
                            builder.ins().uextend(target_cl_ty, val)
                        }
                    } else {
                        builder.ins().ireduce(target_cl_ty, val)
                    }
                } else {
                    val
                }
            }
            Rvalue::Aggregate(kind, ops) => Self::translate_aggregate(
                func_mir,
                builder,
                vars,
                string_ids,
                module,
                func_ids,
                struct_fields,
                field_types,
                enum_defs,
                kind,
                ops,
                reuse_target,
            ),
            Rvalue::VTableLoad { vtable, method_idx } => {
                let fat_ptr_val =
                    Self::translate_operand(builder, vtable, vars, string_ids, module, func_ids);
                let vtable_ptr =
                    builder
                        .ins()
                        .load(types::I64, MemFlags::trusted(), fat_ptr_val, 16);
                let offset = (*method_idx * 8) as i32;
                builder
                    .ins()
                    .load(types::I64, MemFlags::trusted(), vtable_ptr, offset)
            }
            Rvalue::FatPtrData(fat_ptr) => {
                let fat_ptr_val =
                    Self::translate_operand(builder, fat_ptr, vars, string_ids, module, func_ids);
                builder
                    .ins()
                    .load(types::I64, MemFlags::trusted(), fat_ptr_val, 8)
            }
            Rvalue::PtrLoad(ptr_op) => {
                let ptr =
                    Self::translate_operand(builder, ptr_op, vars, string_ids, module, func_ids);
                builder.ins().load(types::I64, MemFlags::trusted(), ptr, 0)
            }
            Rvalue::VectorSplat(op, width) => {
                let val = Self::translate_operand(builder, op, vars, string_ids, module, func_ids);
                let inner_ty = builder.func.dfg.value_type(val);
                let vec_ty = inner_ty.by(*width as u32).expect("invalid splat width");
                builder.ins().splat(vec_ty, val)
            }
            Rvalue::VectorLoad(obj, idx, width) => {
                let o = Self::translate_operand(builder, obj, vars, string_ids, module, func_ids);
                let i = Self::translate_operand(builder, idx, vars, string_ids, module, func_ids);
                let data_ptr =
                    builder
                        .ins()
                        .load(types::I64, MemFlags::trusted().with_readonly(), o, 8);
                let offset = builder.ins().imul_imm(i, 8);
                let addr = builder.ins().iadd(data_ptr, offset);
                let vec_ty = types::I64.by(*width as u32).unwrap();
                builder.ins().load(vec_ty, MemFlags::trusted(), addr, 0)
            }
            Rvalue::VectorReduce(op, vec_op, width) => {
                let v =
                    Self::translate_operand(builder, vec_op, vars, string_ids, module, func_ids);
                let mut acc = builder.ins().extractlane(v, 0);
                for lane in 1..*width {
                    let lane_val = builder.ins().extractlane(v, lane as u8);
                    acc = match op {
                        BinOp::Add => builder.ins().iadd(acc, lane_val),
                        BinOp::Mul => builder.ins().imul(acc, lane_val),
                        BinOp::BitAnd => builder.ins().band(acc, lane_val),
                        BinOp::BitOr => builder.ins().bor(acc, lane_val),
                        BinOp::BitXor => builder.ins().bxor(acc, lane_val),
                        _ => unreachable!("non-associative op in VectorReduce"),
                    };
                }
                acc
            }
            Rvalue::VectorFMA(a_op, b_op, c_op) => {
                let a = Self::translate_operand(builder, a_op, vars, string_ids, module, func_ids);
                let b = Self::translate_operand(builder, b_op, vars, string_ids, module, func_ids);
                let c = Self::translate_operand(builder, c_op, vars, string_ids, module, func_ids);
                let ty = builder.func.dfg.value_type(a);
                if ty.is_int() || ty.lane_type().is_int() {
                    let prod = builder.ins().imul(a, b);
                    builder.ins().iadd(prod, c)
                } else {
                    builder.ins().fma(a, b, c)
                }
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use crate::test_utils::{call_i64, call_i64_1, call_i64_2, compile};

    #[test]
    fn test_translate_rvalue_use() {
        let mut cg = compile("fn f(x: i64) -> i64:\n    return x\n");
        assert_eq!(call_i64_1(&mut cg, "f", 42), 42);
    }

    #[test]
    fn test_translate_rvalue_ref() {
        let mut cg = compile("fn f(x: i64) -> i64:\n    return x\n");
        assert_eq!(call_i64_1(&mut cg, "f", 99), 99);
    }

    #[test]
    fn test_translate_rvalue_cast_int_to_int() {
        let mut cg = compile("fn f(x: i64) -> i64:\n    return x\n");
        assert_eq!(call_i64_1(&mut cg, "f", 7), 7);
    }

    #[test]
    fn test_translate_rvalue_get_index_list() {
        let code = "fn f() -> i64:\n    let xs = [10, 20, 30]\n    return xs[1]\n";
        let _cg = compile(code);
    }

    #[test]
    fn test_translate_rvalue_get_attr_struct() {
        let code = "struct P:\n    x: i64\n    y: i64\n\nfn f() -> i64:\n    let p = P(10, 32)\n    return p.x + p.y\n";
        let mut cg = compile(code);
        assert_eq!(call_i64(&mut cg, "f"), 42);
    }

    #[test]
    fn test_translate_rvalue_aggregate_tuple() {
        let mut cg =
            compile("fn f(a: i64, b: i64) -> i64:\n    let t = (a, b)\n    return t[0] + t[1]\n");
        assert_eq!(call_i64_2(&mut cg, "f", 10, 32), 42);
    }

    #[test]
    fn test_translate_rvalue_constant_int() {
        let mut cg = compile("fn f() -> i64:\n    return 42\n");
        assert_eq!(call_i64(&mut cg, "f"), 42);
    }

    #[test]
    fn test_translate_rvalue_move() {
        let mut cg = compile("fn f(x: i64) -> i64:\n    return x\n");
        assert_eq!(call_i64_1(&mut cg, "f", 42), 42);
    }
}
