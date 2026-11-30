use crate::mir::*;
use crate::semantic::SemanticError;
use crate::span::Span;
use rustc_hash::FxHashMap as HashMap;
use rustc_hash::FxHashSet as HashSet;
use std::collections::VecDeque;

/// Runtime calls that mutate a container in place, keyed to the receiver's
/// position in the lowered call. Every stdlib method that mutates its
/// receiver (`append`, `insert`, `remove`, `sort`, `add`, `discard`, `pop`,
/// `setdefault`, `update`, `clear`, ...; see `call_method.rs`) must be
/// listed here, mirroring the ownership pass's `RUNTIME_ESCAPES` table --
/// otherwise the checker cannot see the mutation and a live borrow (an
/// explicit `&x`, or the implicit borrow a `for`/comprehension takes over
/// its iterable) will silently race it at runtime instead of failing to
/// compile.
const MUTATES_RECEIVER: &[(&str, usize)] = &[
    ("__olive_list_append", 0),
    ("__olive_list_insert", 0),
    ("__olive_list_extend", 0),
    ("__olive_list_extend_typed", 0),
    ("__olive_list_remove", 0),
    ("__olive_list_pop", 0),
    ("__olive_list_reverse", 0),
    ("__olive_list_sort_int", 0),
    ("__olive_list_sort_float", 0),
    ("__olive_list_sort_f32", 0),
    ("__olive_list_sort_str", 0),
    ("__olive_list_clear", 0),
    ("__olive_list_clear_typed", 0),
    ("__olive_set_add", 0),
    ("__olive_set_add_typed", 0),
    ("__olive_set_remove", 0),
    ("__olive_set_remove_typed", 0),
    ("__olive_set_remove_checked", 0),
    ("__olive_set_remove_checked_typed", 0),
    ("__olive_set_clear", 0),
    ("__olive_set_clear_typed", 0),
    ("__olive_obj_set", 0),
    ("__olive_obj_set_typed", 0),
    ("__olive_obj_set_owned_typed", 0),
    ("__olive_obj_set_replacing_typed", 0),
    ("__olive_obj_remove", 0),
    ("__olive_obj_clear", 0),
    ("__olive_obj_clear_typed", 0),
    ("__olive_obj_pop_default", 0),
    ("__olive_obj_pop_default_typed", 0),
    ("__olive_obj_pop_checked", 0),
    ("__olive_obj_pop_checked_typed", 0),
    ("__olive_obj_setdefault", 0),
    ("__olive_obj_setdefault_typed", 0),
    ("__olive_obj_update", 0),
    ("__olive_obj_update_typed", 0),
];

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum LocalState {
    Initialized,
    Moved,
    Dead,
}

#[derive(Debug, Clone, PartialEq, Eq)]
struct FlowState {
    locals: Vec<LocalState>,
    borrows: Vec<(usize, bool)>,
    self_fields: HashSet<String>,
}

impl FlowState {
    fn new(num_locals: usize) -> Self {
        Self {
            locals: vec![LocalState::Dead; num_locals],
            borrows: vec![(0, false); num_locals],
            self_fields: HashSet::default(),
        }
    }

    fn get(&self, local: Local) -> LocalState {
        self.locals
            .get(local.0)
            .copied()
            .unwrap_or(LocalState::Dead)
    }

    fn set(&mut self, local: Local, state: LocalState) -> Result<(), String> {
        if local.0 < self.locals.len() {
            let current_borrows = self.borrows[local.0];
            if current_borrows.0 > 0 || current_borrows.1 {
                if state != LocalState::Initialized {
                    return Err("cannot move or drop variable while it is borrowed".to_string());
                } else {
                    return Err("cannot reassign variable while it is borrowed".to_string());
                }
            }
            self.locals[local.0] = state;
            if state != LocalState::Initialized {
                self.borrows[local.0] = (0, false);
            }
        }
        Ok(())
    }

    fn join(&mut self, other: &FlowState) -> bool {
        let mut changed = false;
        let len = self.locals.len().max(other.locals.len());
        if self.locals.len() < len {
            self.locals.resize(len, LocalState::Dead);
            self.borrows.resize(len, (0, false));
        }
        for (i, other_state) in other.locals.iter().enumerate() {
            let merged = merge_states(self.locals[i], *other_state);
            if merged != self.locals[i] {
                self.locals[i] = merged;
                changed = true;
            }
        }
        for (b1, b2) in self.borrows.iter_mut().zip(other.borrows.iter()) {
            let new_count = b1.0.max(b2.0);
            let new_mut = b1.1 || b2.1;
            if b1.0 != new_count || b1.1 != new_mut {
                *b1 = (new_count, new_mut);
                changed = true;
            }
        }

        let mut new_self_fields = HashSet::default();
        for f in &self.self_fields {
            if other.self_fields.contains(f) {
                new_self_fields.insert(f.clone());
            }
        }
        if self.self_fields != new_self_fields {
            self.self_fields = new_self_fields;
            changed = true;
        }

        changed
    }
}

fn merge_states(a: LocalState, b: LocalState) -> LocalState {
    match (a, b) {
        (LocalState::Moved, _) | (_, LocalState::Moved) => LocalState::Moved,
        (LocalState::Initialized, _) | (_, LocalState::Initialized) => LocalState::Initialized,
        _ => LocalState::Dead,
    }
}

pub struct BorrowChecker<'a> {
    pub func: &'a MirFunction,
    pub errors: Vec<SemanticError>,
    pub liveness: Liveness,
    pub provenance: HashMap<Local, Local>,
    pub struct_fields: &'a HashMap<String, Vec<String>>,
}

impl<'a> BorrowChecker<'a> {
    pub fn new(func: &'a MirFunction, struct_fields: &'a HashMap<String, Vec<String>>) -> Self {
        let liveness = Liveness::compute(func);
        Self {
            func,
            liveness,
            errors: Vec::new(),
            provenance: HashMap::default(),
            struct_fields,
        }
    }

    pub fn check(&mut self) {
        if self.func.basic_blocks.is_empty() {
            return;
        }

        let num_blocks = self.func.basic_blocks.len();
        let num_locals = self.func.locals.len();

        let mut entry_states: Vec<Option<FlowState>> = vec![None; num_blocks];

        let mut init_state = FlowState::new(num_locals);
        // Local(0) is _return, always initialized to a default in start_function
        let _ = init_state.set(Local(0), LocalState::Initialized);
        for i in 1..=self.func.arg_count {
            if i < num_locals {
                let _ = init_state.set(Local(i), LocalState::Initialized);
            }
        }
        entry_states[0] = Some(init_state);

        let mut worklist: VecDeque<usize> = VecDeque::new();
        worklist.push_back(0);
        let mut in_worklist: Vec<bool> = vec![false; num_blocks];
        in_worklist[0] = true;

        while let Some(bb_idx) = worklist.pop_front() {
            in_worklist[bb_idx] = false;

            let state = match &entry_states[bb_idx] {
                Some(s) => s.clone(),
                None => continue,
            };

            let mut state = state;
            let bb = &self.func.basic_blocks[bb_idx];

            for (stmt_idx, stmt) in bb.statements.iter().enumerate() {
                self.transfer_stmt(stmt, &mut state);
                let live_after = &self.liveness.live_after[bb_idx][stmt_idx + 1];
                self.release_dead_borrows(&mut state, live_after);
            }

            let successors = self.successors(bb);
            let term_idx = bb.statements.len();
            if let Some(term) = &bb.terminator {
                self.check_terminator(term, &mut state);
            }

            let live_after_term = &self.liveness.live_after[bb_idx][term_idx];
            self.release_dead_borrows(&mut state, live_after_term);

            for succ in successors {
                let changed = match &mut entry_states[succ] {
                    None => {
                        entry_states[succ] = Some(state.clone());
                        true
                    }
                    Some(existing) => existing.join(&state),
                };
                if changed && !in_worklist[succ] {
                    worklist.push_back(succ);
                    in_worklist[succ] = true;
                }
            }
        }
    }

    fn transfer_stmt(&mut self, stmt: &Statement, state: &mut FlowState) {
        match &stmt.kind {
            StatementKind::Assign(lhs, rvalue) => {
                self.check_rvalue(rvalue, state, stmt.span);

                match rvalue {
                    Rvalue::Ref(rhs) | Rvalue::MutRef(rhs) => {
                        self.provenance.insert(*lhs, *rhs);
                    }
                    Rvalue::Use(Operand::Copy(rhs)) | Rvalue::Use(Operand::Move(rhs)) => {
                        if let Some(prov) = self.provenance.get(rhs).cloned() {
                            self.provenance.insert(*lhs, prov);
                        } else {
                            self.provenance.remove(lhs);
                        }
                    }
                    Rvalue::Call { func, args } if Self::is_borrow_passthrough(func) => {
                        let carried = args.first().and_then(|a| match a {
                            Operand::Copy(rhs) | Operand::Move(rhs) => {
                                self.provenance.get(rhs).cloned()
                            }
                            Operand::Constant(_) => None,
                        });
                        match carried {
                            Some(prov) => {
                                self.provenance.insert(*lhs, prov);
                            }
                            None => {
                                self.provenance.remove(lhs);
                            }
                        }
                    }
                    _ => {
                        self.provenance.remove(lhs);
                    }
                }

                if let Err(msg) = state.set(*lhs, LocalState::Initialized) {
                    let name = self.local_name(*lhs);
                    self.errors.push(self.borrow_error(
                        "E0500",
                        "conflicting assignment",
                        stmt.span,
                        format!("{msg} `{name}`"),
                        "each value may only be used once after it is moved",
                    ));
                }
            }
            StatementKind::SetAttr(obj, field, val) => {
                self.check_mutation(obj, state, stmt.span);
                self.check_operand(obj, state, stmt.span);
                self.check_operand(val, state, stmt.span);

                if self.func.name.ends_with("::__init__")
                    && let Operand::Copy(local) | Operand::Move(local) = obj
                    && local.0 == 1
                {
                    state.self_fields.insert(field.clone());
                }
            }
            StatementKind::SetIndex(obj, idx, val, _) => {
                self.check_mutation(obj, state, stmt.span);
                self.check_operand(obj, state, stmt.span);
                self.check_operand(idx, state, stmt.span);
                self.check_operand(val, state, stmt.span);
            }
            StatementKind::StorageLive(local) => {
                let _ = state.set(*local, LocalState::Initialized);
            }
            StatementKind::StorageDead(local) => {
                let _ = state.set(*local, LocalState::Dead);
            }
            StatementKind::Drop(local) => {
                if state.get(*local) == LocalState::Initialized
                    && let Err(msg) = state.set(*local, LocalState::Moved)
                {
                    let name = self.local_name(*local);
                    self.errors.push(self.borrow_error(
                        "E0507",
                        "value used after its lifetime ends",
                        stmt.span,
                        format!("{msg} `{name}`"),
                        "restructure the code so the value is not used after it is dropped",
                    ));
                }
            }
            StatementKind::VectorStore(obj, idx, val) => {
                self.check_mutation(obj, state, stmt.span);
                self.check_operand(obj, state, stmt.span);
                self.check_operand(idx, state, stmt.span);
                self.check_operand(val, state, stmt.span);
            }
            StatementKind::PtrStore(ptr, val) => {
                self.check_operand(ptr, state, stmt.span);
                self.check_operand(val, state, stmt.span);
            }
            // Emitted after the optimizer; the checker runs before it.
            StatementKind::GenCheck { .. } => {}
        }
    }

    fn check_terminator(&mut self, term: &Terminator, state: &mut FlowState) {
        match &term.kind {
            TerminatorKind::SwitchInt { discr, .. } => {
                self.check_operand(discr, state, term.span);
            }
            TerminatorKind::Return => {
                if self.func.name.ends_with("::__init__") {
                    let struct_name = self.func.name.trim_end_matches("::__init__");
                    if let Some(fields) = self.struct_fields.get(struct_name) {
                        for field in fields {
                            if !state.self_fields.contains(field) {
                                self.errors.push(self.borrow_error(
                                    "E0506",
                                    format!("field `{field}` may be left uninitialized"),
                                    term.span,
                                    format!("`{struct_name}.{field}` is not set on every path through `__init__`"),
                                    format!("assign `self.{field} = ...` before every `return`"),
                                ));
                            }
                        }
                    }
                }
            }
            TerminatorKind::Goto { .. } | TerminatorKind::Unreachable => {}
        }
    }

    fn successors(&self, bb: &BasicBlock) -> Vec<usize> {
        match &bb.terminator {
            Some(t) => match &t.kind {
                TerminatorKind::Goto { target } => vec![target.0],
                TerminatorKind::SwitchInt {
                    targets, otherwise, ..
                } => {
                    let mut succs: Vec<usize> = targets.iter().map(|(_, bb)| bb.0).collect();
                    succs.push(otherwise.0);
                    succs
                }
                TerminatorKind::Return | TerminatorKind::Unreachable => vec![],
            },
            None => vec![],
        }
    }

    fn check_rvalue(&mut self, rvalue: &Rvalue, state: &mut FlowState, span: Span) {
        match rvalue {
            Rvalue::Use(op) | Rvalue::FatPtrData(op) => self.check_operand(op, state, span),
            Rvalue::BinaryOp(_, lhs, rhs) => {
                self.check_operand(lhs, state, span);
                self.check_operand(rhs, state, span);
            }
            Rvalue::UnaryOp(_, op) => self.check_operand(op, state, span),
            Rvalue::Call { func, args } => {
                self.check_operand(func, state, span);
                if let Operand::Constant(Constant::Function(name)) = func
                    && let Some(&(_, pos)) = MUTATES_RECEIVER.iter().find(|&&(n, _)| n == name)
                    && let Some(receiver) = args.get(pos)
                {
                    self.check_mutation(receiver, state, span);
                }
                for arg in args {
                    self.check_operand(arg, state, span);
                }
            }
            Rvalue::Aggregate(_, ops) => {
                for op in ops {
                    self.check_operand(op, state, span);
                }
            }
            Rvalue::GetAttr(op, _) => self.check_operand(op, state, span),
            Rvalue::GetIndex(obj, idx, _) => {
                self.check_operand(obj, state, span);
                self.check_operand(idx, state, span);
            }
            Rvalue::GetTag(op)
            | Rvalue::GetTypeId(op)
            | Rvalue::Cast(op, _)
            | Rvalue::GenOf(op) => self.check_operand(op, state, span),
            Rvalue::Ref(local) => {
                let s = state.get(*local);
                if s != LocalState::Initialized {
                    let name = self.local_name(*local);
                    self.errors.push(self.borrow_error(
                        "E0502",
                        format!("`{name}` is borrowed before it holds a value"),
                        span,
                        "borrow of possibly-uninitialized or moved value",
                        format!("assign to `{name}` before borrowing it"),
                    ));
                }
                let borrow = &mut state.borrows[local.0];
                if borrow.1 {
                    let name = self.local_name(*local);
                    self.errors.push(self.borrow_error(
                        "E0503",
                        format!("cannot borrow `{name}` as immutable"),
                        span,
                        "already borrowed as mutable here",
                        "end the mutable borrow before taking a shared borrow",
                    ));
                }
                borrow.0 += 1;
            }
            Rvalue::MutRef(local) => {
                let s = state.get(*local);
                if s != LocalState::Initialized {
                    let name = self.local_name(*local);
                    self.errors.push(self.borrow_error(
                        "E0502",
                        format!("`{name}` is mutably borrowed before it holds a value"),
                        span,
                        "mutable borrow of possibly-uninitialized or moved value",
                        format!("assign to `{name}` before borrowing it"),
                    ));
                }
                let decl = &self.func.locals[local.0];
                if !decl.is_mut {
                    let name = self.local_name(*local);
                    self.errors.push(self.borrow_error(
                        "E0505",
                        format!("cannot mutably borrow immutable variable `{name}`"),
                        span,
                        "this variable is not declared `mut`",
                        format!("declare it mutable: `let mut {name} = ...`"),
                    ));
                }
                let borrow = &mut state.borrows[local.0];
                if borrow.0 > 0 || borrow.1 {
                    let name = self.local_name(*local);
                    self.errors.push(self.borrow_error(
                        "E0503",
                        format!("cannot borrow `{name}` as mutable more than once"),
                        span,
                        "already borrowed here",
                        "a value may have only one mutable borrow at a time",
                    ));
                }
                borrow.1 = true;
            }
            Rvalue::PtrLoad(op) => self.check_operand(op, state, span),
            Rvalue::VTableLoad { vtable, .. } => self.check_operand(vtable, state, span),
            Rvalue::VectorSplat(op, _) | Rvalue::VectorReduce(_, op, _) => {
                self.check_operand(op, state, span)
            }
            Rvalue::VectorLoad(obj, idx, _) => {
                self.check_operand(obj, state, span);
                self.check_operand(idx, state, span);
            }
            Rvalue::VectorFMA(a, b, c) => {
                self.check_operand(a, state, span);
                self.check_operand(b, state, span);
                self.check_operand(c, state, span);
            }
        }
    }

    fn check_mutation(&mut self, op: &Operand, state: &FlowState, span: Span) {
        if let Operand::Copy(local) | Operand::Move(local) = op {
            let borrow = state.borrows[local.0];
            if borrow.0 > 0 {
                let name = self.local_name(*local);
                self.errors.push(self.borrow_error(
                    "E0504",
                    format!("cannot mutate `{name}` while it is borrowed"),
                    span,
                    "mutation occurs here",
                    "let the outstanding borrow end before mutating the value",
                ));
            }
        }
    }

    fn check_operand(&mut self, op: &Operand, state: &mut FlowState, span: Span) {
        match op {
            Operand::Copy(local) | Operand::Move(local) => {
                match state.get(*local) {
                    LocalState::Dead => {
                        let is_unnamed = self
                            .func
                            .locals
                            .get(local.0)
                            .is_none_or(|d| d.name.is_none());
                        if is_unnamed {
                            return;
                        }
                        let name = self.local_name(*local);
                        self.errors.push(self.borrow_error(
                            "E0502",
                            format!("use of possibly-uninitialized variable `{name}`"),
                            span,
                            "used here before it is guaranteed to hold a value",
                            format!("assign to `{name}` on every path that reaches this use"),
                        ));
                    }
                    LocalState::Moved => {
                        let name = self.local_name(*local);
                        self.errors.push(self.borrow_error(
                        "E0501",
                        format!("use of moved value `{name}`"),
                        span,
                        "value used here after move",
                        format!("clone `{name}` before the move, or restructure so it is not moved away"),
                    ));
                    }
                    LocalState::Initialized => {
                        if let Operand::Move(local) = op
                            && self.is_move_type(&self.func.locals[local.0].ty)
                            && let Err(msg) = state.set(*local, LocalState::Moved)
                        {
                            let name = self.local_name(*local);
                            self.errors.push(self.borrow_error(
                                "E0501",
                                "conflicting move",
                                span,
                                format!("{msg} `{name}`"),
                                "a value cannot be moved more than once",
                            ));
                        }
                    }
                }
            }
            Operand::Constant(_) => {}
        }
    }

    fn release_dead_borrows(&self, state: &mut FlowState, live_locals: &HashSet<Local>) {
        let mut still_borrowed = HashSet::default();
        for (ref_var, &pointed_var) in &self.provenance {
            if live_locals.contains(ref_var) {
                still_borrowed.insert(pointed_var);
            }
        }

        for (ref_var, &pointed_var) in &self.provenance {
            if !live_locals.contains(ref_var) && !still_borrowed.contains(&pointed_var) {
                let borrow = &mut state.borrows[pointed_var.0];
                if borrow.0 > 0 {
                    borrow.0 -= 1;
                } else {
                    borrow.1 = false;
                }
            }
        }
    }

    fn local_name(&self, local: Local) -> String {
        self.func
            .locals
            .get(local.0)
            .and_then(|decl| decl.name.as_ref())
            .cloned()
            .unwrap_or_else(|| format!("_{}", local.0))
    }

    fn is_move_type(&self, ty: &crate::semantic::types::Type) -> bool {
        ty.is_move_type()
    }

    /// Runtime calls whose result keeps aliasing their first argument, so a
    /// borrow of that argument must stay alive for as long as the result is
    /// used, not just until the call. `__olive_iter`/`iter` (comprehension
    /// desugar's alias for the same symbol) build a cursor into the source
    /// container; classify any future function of this shape here or the
    /// checker will release the borrow too early and let a reassignment of
    /// the source race the still-live cursor.
    fn is_borrow_passthrough(func: &Operand) -> bool {
        matches!(
            func,
            Operand::Constant(Constant::Function(name))
                if name == "__olive_iter" || name == "iter"
        )
    }

    /// Build a borrow-check diagnostic anchored at `span`. Centralizes the
    /// `code`/`headline`/`label`/`help` shape so every violation reads the same.
    fn borrow_error(
        &self,
        code: &str,
        headline: impl Into<String>,
        span: Span,
        label: impl Into<String>,
        help: impl Into<String>,
    ) -> SemanticError {
        SemanticError::rich(
            crate::compile::errors::Diagnostic::error(code, headline, span)
                .label(label)
                .help(help),
        )
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::lexer::Lexer;
    use crate::mir::MirBuilder;
    use crate::parser::Parser;
    use crate::semantic::{Resolver, TypeChecker};

    fn borrow_check(src: &str) -> Vec<SemanticError> {
        let tokens = Lexer::new(src, 0).tokenise().unwrap();
        let prog = Parser::new(tokens).parse_program().unwrap();
        let mut r = Resolver::new();
        r.resolve_program(&prog);
        let mut tc = TypeChecker::new();
        tc.check_program(&prog);
        let mut builder = MirBuilder::new(
            &tc.expr_types,
            &tc.expr_kwarg_maps,
            &tc.type_env[0],
            tc.struct_fields.clone(),
            &tc.traits,
            HashSet::default(),
            tc.enum_defs.clone(),
        );
        builder.build_program(&prog);
        let mut all_errors = Vec::new();
        for func in &builder.functions {
            let mut bc = BorrowChecker::new(func, &tc.struct_fields);
            bc.check();
            all_errors.extend(bc.errors);
        }
        all_errors
    }

    #[test]
    fn simple_int_binding_no_errors() {
        let errors = borrow_check("let x = 42\n");
        assert!(errors.is_empty(), "unexpected errors: {:?}", errors);
    }

    #[test]
    fn function_with_args_no_errors() {
        let errors = borrow_check("fn add(a: i64, b: i64) -> i64:\n    return a + b\n");
        assert!(errors.is_empty(), "unexpected errors: {:?}", errors);
    }

    #[test]
    fn arithmetic_no_borrow_errors() {
        let errors = borrow_check(
            "fn compute(n: i64) -> i64:\n    let x = n * 2\n    let y = x + 1\n    return y\n",
        );
        assert!(errors.is_empty(), "unexpected errors: {:?}", errors);
    }

    #[test]
    fn if_branches_no_errors() {
        let errors = borrow_check(
            "fn abs(x: i64) -> i64:\n    if x < 0:\n        return 0 - x\n    return x\n",
        );
        assert!(errors.is_empty(), "unexpected errors: {:?}", errors);
    }

    #[test]
    fn while_loop_no_errors() {
        let errors = borrow_check(
            "fn sum(n: i64) -> i64:\n    let s = 0\n    let i = 0\n    while i < n:\n        s = s + i\n        i = i + 1\n    return s\n",
        );
        assert!(errors.is_empty(), "unexpected errors: {:?}", errors);
    }

    #[test]
    fn multiple_functions_all_clean() {
        let errors = borrow_check(
            "fn foo(a: i64) -> i64:\n    return a + 1\n\nfn bar(b: i64) -> i64:\n    return foo(b)\n",
        );
        assert!(errors.is_empty(), "unexpected errors: {:?}", errors);
    }

    #[test]
    fn nested_calls_no_errors() {
        let errors = borrow_check(
            "fn double(x: i64) -> i64:\n    return x * 2\n\nfn quad(x: i64) -> i64:\n    return double(double(x))\n",
        );
        assert!(errors.is_empty(), "unexpected errors: {:?}", errors);
    }

    #[test]
    fn struct_field_access_no_errors() {
        let errors = borrow_check(
            "struct Point:\n    x: i64\n    y: i64\n\nfn dist(p: Point) -> i64:\n    return p.x + p.y\n",
        );
        assert!(errors.is_empty(), "unexpected errors: {:?}", errors);
    }

    #[test]
    fn list_operations_no_errors() {
        let errors = borrow_check(
            "fn sum(xs: [i64]) -> i64:\n    let s = 0\n    for x in xs:\n        s = s + x\n    return s\n",
        );
        assert!(errors.is_empty(), "unexpected errors: {:?}", errors);
    }

    #[test]
    fn recursive_function_no_errors() {
        let errors = borrow_check(
            "fn fib(n: i64) -> i64:\n    if n <= 1:\n        return n\n    return fib(n - 1) + fib(n - 2)\n",
        );
        assert!(errors.is_empty(), "unexpected errors: {:?}", errors);
    }

    #[test]
    fn ref_borrow_no_errors() {
        let errors = borrow_check(
            "fn inspect(r: &i64) -> i64:\n    return 0\n\nfn caller() -> i64:\n    let x = 42\n    inspect(&x)\n    return x\n",
        );
        assert!(errors.is_empty(), "unexpected errors: {:?}", errors);
    }

    #[test]
    fn move_into_function_no_errors() {
        let errors = borrow_check(
            "fn consume(xs: [i64]) -> i64:\n    return 0\n\nfn caller() -> i64:\n    let xs = [1, 2, 3]\n    consume(xs)\n    return 0\n",
        );
        assert!(errors.is_empty(), "unexpected errors: {:?}", errors);
    }

    #[test]
    fn call_while_borrowed_is_valid() {
        // Arguments are borrows, so passing `xs` while `r` is live moves
        // nothing; the caller still owns and frees the list.
        let errors = borrow_check(
            "fn consume(xs: [i64]) -> i64:\n    return 0\n\nfn read(r: &[i64]) -> i64:\n    return 0\n\nfn caller() -> i64:\n    let mut xs = [1, 2]\n    let r = &xs\n    consume(xs)\n    read(r)\n    return 0\n",
        );
        assert!(errors.is_empty(), "unexpected errors: {:?}", errors);
    }

    #[test]
    fn match_arm_bindings_no_errors() {
        let errors = borrow_check(
            "enum Opt:\n    Some(i64)\n    Nil\n\nfn unwrap_or(o: Opt, default: i64) -> i64:\n    match o:\n        case Some(v):\n            return v\n        case Nil:\n            return default\n",
        );
        assert!(errors.is_empty(), "unexpected errors: {:?}", errors);
    }

    #[test]
    fn multiple_return_paths_no_errors() {
        let errors = borrow_check(
            "fn clamp(x: i64, lo: i64, hi: i64) -> i64:\n    if x < lo:\n        return lo\n    if x > hi:\n        return hi\n    return x\n",
        );
        assert!(errors.is_empty(), "unexpected errors: {:?}", errors);
    }

    #[test]
    fn deeply_nested_loops_no_errors() {
        let errors = borrow_check(
            "fn mat_sum(n: i64) -> i64:\n    let s = 0\n    let i = 0\n    while i < n:\n        let j = 0\n        while j < n:\n            s = s + i * j\n            j = j + 1\n        i = i + 1\n    return s\n",
        );
        assert!(errors.is_empty(), "unexpected errors: {:?}", errors);
    }

    #[test]
    fn nll_named_reference_releases_borrow() {
        let errors = borrow_check(
            "fn consume(xs: [i64]) -> i64:\n    return 0\n\nfn read(r: &[i64]) -> i64:\n    return 0\n\nfn caller() -> i64:\n    let mut xs = [1, 2]\n    let r = &xs\n    read(r)\n    consume(xs)\n    return 0\n",
        );
        assert!(errors.is_empty(), "unexpected errors: {:?}", errors);
    }

    #[test]
    fn void_fn_if_elif_no_else_no_errors() {
        let errors = borrow_check(
            "fn side(x: i64) -> i64:\n    return x\n\nfn run(x: i64):\n    if x == 0:\n        side(x)\n    elif x > 0:\n        side(x)\n",
        );
        assert!(errors.is_empty(), "unexpected errors: {:?}", errors);
    }

    #[test]
    fn void_fn_if_no_else_no_errors() {
        let errors = borrow_check(
            "fn side(x: i64) -> i64:\n    return x\n\nfn run(x: i64):\n    if x == 0:\n        side(x)\n",
        );
        assert!(errors.is_empty(), "unexpected errors: {:?}", errors);
    }
}
