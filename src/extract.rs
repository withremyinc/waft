use std::path::Path;

use oxc_allocator::Allocator;
use oxc_ast::ast::*;
use oxc_ast_visit::{Visit, walk};
use oxc_parser::Parser;
use oxc_semantic::{Scoping, SemanticBuilder};
use oxc_span::{GetSpan, SourceType};
use oxc_syntax::scope::{ScopeFlags, ScopeId};
use rustc_hash::FxHashMap;

use crate::spt::{
    AncestorFrame, LeafFeatures, SptLeaf, featurize_leaves_compact, featurize_leaves_with_counts,
};

#[derive(Debug, Clone, Copy)]
pub struct ExtractOptions {
    /// Minimum number of SPT leaves for a function/method/callback to be indexed.
    pub min_leaves: u32,
    /// Retain per-leaf feature lists (needed for Phase II Prune & line attribution).
    pub retain_leaves: bool,
}

impl Default for ExtractOptions {
    fn default() -> Self {
        Self {
            min_leaves: 10,
            retain_leaves: false,
        }
    }
}

#[derive(Debug, Clone)]
pub struct ExtractedUnit {
    pub name: String,
    pub byte_start: u32,
    pub byte_end: u32,
    pub line_start: u32,
    pub line_end: u32,
    pub leaf_count: u32,
    pub logic_nodes: u32,
    pub features: Vec<u64>,
    pub leaves: Option<Vec<LeafFeatures>>,
    pub feature_counts: Option<FxHashMap<u64, u32>>,
}

#[derive(Debug, Clone)]
pub struct QueryFeatures {
    pub leaf_count: u32,
    pub features: Vec<u64>,
    pub leaves: Vec<LeafFeatures>,
    pub feature_counts: FxHashMap<u64, u32>,
}

/// Fast newline byte offset table for O(log L) byte-offset -> 1-based line conversion.
#[derive(Debug, Clone)]
pub struct LineIndex {
    line_starts: Vec<u32>,
}

impl LineIndex {
    pub fn new(source: &str) -> Self {
        let mut line_starts = Vec::with_capacity(source.len() / 40 + 1);
        line_starts.push(0);
        for (i, b) in source.bytes().enumerate() {
            if b == b'\n' {
                line_starts.push((i + 1) as u32);
            }
        }
        Self { line_starts }
    }

    /// 1-based line number for a byte offset.
    pub fn line_of(&self, byte_offset: u32) -> u32 {
        match self.line_starts.binary_search(&byte_offset) {
            Ok(idx) => (idx + 1) as u32,
            Err(idx) => idx.max(1) as u32,
        }
    }

    /// Byte range [start, end) covering 1-based inclusive line range `start_line..=end_line`.
    pub fn line_range_bytes(&self, start_line: u32, end_line: u32, source_len: u32) -> (u32, u32) {
        let s_idx = start_line.saturating_sub(1) as usize;
        let e_idx = end_line as usize;
        let start = self.line_starts.get(s_idx).copied().unwrap_or(source_len);
        let end = self.line_starts.get(e_idx).copied().unwrap_or(source_len);
        (start, end)
    }
}

pub fn source_type_for_path(path: &Path) -> SourceType {
    SourceType::from_path(path).unwrap_or_else(|_| SourceType::tsx())
}

/// Extract all searchable units (functions, methods, arrow functions, callbacks) from a source file.
pub fn extract_file_units(
    source: &str,
    path: &Path,
    opts: ExtractOptions,
) -> Vec<ExtractedUnit> {
    let allocator = Allocator::default();
    let source_type = source_type_for_path(path);
    let parsed = Parser::new(&allocator, source, source_type).parse();
    if parsed.program.body.is_empty() && !parsed.diagnostics.is_empty() {
        return Vec::new();
    }

    let semantic = SemanticBuilder::new()
        .with_build_nodes(false)
        .build(&parsed.program)
        .semantic;
    let scoping = semantic.scoping();
    let line_index = LineIndex::new(source);

    let mut collector = FileCollector::new(scoping, opts);
    collector.visit_program(&parsed.program);
    collector.finish(&line_index)
}

/// Extract Aroma features from a specific 1-based line range within a real file,
/// using full file semantic scoping so local variables declared above the span are still `#VAR`.
pub fn extract_span_query(
    source: &str,
    path: &Path,
    start_line: u32,
    end_line: u32,
) -> Option<QueryFeatures> {
    let allocator = Allocator::default();
    let source_type = source_type_for_path(path);
    let parsed = Parser::new(&allocator, source, source_type).parse();
    if parsed.program.body.is_empty() && !parsed.diagnostics.is_empty() {
        return None;
    }

    let semantic = SemanticBuilder::new()
        .with_build_nodes(false)
        .build(&parsed.program)
        .semantic;
    let scoping = semantic.scoping();
    let line_index = LineIndex::new(source);
    let (byte_start, byte_end) = line_index.line_range_bytes(start_line, end_line, source.len() as u32);

    let mut collector = FileCollector::new(
        scoping,
        ExtractOptions {
            min_leaves: 1,
            retain_leaves: true,
        },
    );
    collector.visit_program(&parsed.program);

    let span_leaves: Vec<SptLeaf> = collector
        .leaves
        .into_iter()
        .filter(|l| l.span_start >= byte_start && l.span_end <= byte_end)
        .collect();

    if span_leaves.is_empty() {
        return None;
    }

    let leaf_count = span_leaves.len() as u32;
    let (leaves, features, feature_counts) = featurize_leaves_with_counts(&span_leaves);
    Some(QueryFeatures {
        leaf_count,
        features,
        leaves,
        feature_counts,
    })
}

/// Extract Aroma features from an arbitrary TS/TSX snippet (including partial statements).
pub fn extract_snippet_query(snippet: &str) -> Option<QueryFeatures> {
    let wrapped = format!("async function __waft_query__() {{\n{snippet}\n}}");
    if let Some(q) = extract_raw_snippet(&wrapped, true)
        && q.leaf_count > 0
    {
        return Some(q);
    }
    extract_raw_snippet(snippet, false)
}

fn extract_raw_snippet(code: &str, unwrap_wrapper: bool) -> Option<QueryFeatures> {
    let allocator = Allocator::default();
    let parsed = Parser::new(&allocator, code, SourceType::tsx()).parse();
    if parsed.program.body.is_empty() || (!parsed.diagnostics.is_empty() && unwrap_wrapper) {
        return None;
    }
    let semantic = SemanticBuilder::new()
        .with_build_nodes(false)
        .build(&parsed.program)
        .semantic;
    let scoping = semantic.scoping();

    let mut collector = FileCollector::new(
        scoping,
        ExtractOptions {
            min_leaves: 1,
            retain_leaves: true,
        },
    );
    collector.visit_program(&parsed.program);

    let leaves: Vec<SptLeaf> = if unwrap_wrapper {
        collector
            .leaves
            .into_iter()
            .filter(|l| l.token != "__waft_query__")
            .collect()
    } else {
        collector.leaves
    };

    if leaves.is_empty() {
        return None;
    }
    let leaf_count = leaves.len() as u32;
    let (per_leaf, features, feature_counts) = featurize_leaves_with_counts(&leaves);
    Some(QueryFeatures {
        leaf_count,
        features,
        leaves: per_leaf,
        feature_counts,
    })
}

struct PendingUnit {
    name: String,
    byte_start: u32,
    byte_end: u32,
    leaf_start: usize,
    logic_start: u32,
}

struct CompletedRawUnit {
    name: String,
    byte_start: u32,
    byte_end: u32,
    leaf_start: usize,
    leaf_end: usize,
    logic_nodes: u32,
}

struct FileCollector<'a> {
    scoping: &'a Scoping,
    root_scope_id: ScopeId,
    opts: ExtractOptions,
    ancestors: Vec<AncestorFrame>,
    leaves: Vec<SptLeaf>,
    logic_counter: u32,
    name_hint_stack: Vec<String>,
    class_name_stack: Vec<String>,
    completed: Vec<CompletedRawUnit>,
}

impl<'a> FileCollector<'a> {
    fn new(scoping: &'a Scoping, opts: ExtractOptions) -> Self {
        let root_scope_id = scoping.root_scope_id();
        Self {
            scoping,
            root_scope_id,
            opts,
            ancestors: Vec::with_capacity(64),
            leaves: Vec::with_capacity(512),
            logic_counter: 0,
            name_hint_stack: Vec::with_capacity(16),
            class_name_stack: Vec::with_capacity(8),
            completed: Vec::with_capacity(64),
        }
    }

    fn is_local_symbol(&self, sym_id: oxc_syntax::symbol::SymbolId) -> bool {
        let flags = self.scoping.symbol_flags(sym_id);
        if flags.is_import() {
            return false;
        }
        let scope = self.scoping.symbol_scope_id(sym_id);
        scope != self.root_scope_id
    }

    fn push_ancestor(&mut self, label: &'static str, member_prop: Option<String>) {
        if let Some(parent) = self.ancestors.last_mut() {
            parent.child_idx = parent.child_idx.saturating_add(1);
        }
        self.ancestors.push(AncestorFrame {
            label,
            child_idx: 0,
            member_prop,
        });
    }

    fn pop_ancestor(&mut self) {
        self.ancestors.pop();
    }

    fn push_leaf(&mut self, token: String, span: oxc_span::Span, local_sym: Option<u32>) {
        if let Some(parent) = self.ancestors.last_mut() {
            parent.child_idx = parent.child_idx.saturating_add(1);
        }

        let mut parents = [(0u16, ""); 3];
        let mut parent_len = 0u8;
        let anc_len = self.ancestors.len();
        for (depth, slot) in parents.iter_mut().enumerate() {
            if depth >= anc_len {
                break;
            }
            let frame = &self.ancestors[anc_len - 1 - depth];
            *slot = (frame.child_idx, frame.label);
            parent_len += 1;
        }

        // Aroma Section 3.1 context C(n) for local variables:
        // If parent is `obj.prop` and this leaf is the object (child_idx == 1),
        // use `prop:<property>` instead of `1:#.#`.
        let var_context = if local_sym.is_some() {
            if let Some(parent) = self.ancestors.last() {
                if parent.label == "#.#" && parent.child_idx == 1 {
                    if let Some(ref prop) = parent.member_prop {
                        format!("prop:{prop}")
                    } else {
                        format!("{}:{}", parent.child_idx, parent.label)
                    }
                } else {
                    format!("{}:{}", parent.child_idx, parent.label)
                }
            } else {
                "root".to_string()
            }
        } else {
            String::new()
        };

        self.leaves.push(SptLeaf {
            token,
            span_start: span.start,
            span_end: span.end,
            local_sym,
            parents,
            parent_len,
            var_context,
        });
    }

    fn begin_unit(&self, name: String, span: oxc_span::Span) -> PendingUnit {
        PendingUnit {
            name,
            byte_start: span.start,
            byte_end: span.end,
            leaf_start: self.leaves.len(),
            logic_start: self.logic_counter,
        }
    }

    fn end_unit(&mut self, pending: PendingUnit) {
        let leaf_end = self.leaves.len();
        let leaf_count = leaf_end.saturating_sub(pending.leaf_start) as u32;
        if leaf_count >= self.opts.min_leaves {
            self.completed.push(CompletedRawUnit {
                name: pending.name,
                byte_start: pending.byte_start,
                byte_end: pending.byte_end,
                leaf_start: pending.leaf_start,
                leaf_end,
                logic_nodes: self.logic_counter.saturating_sub(pending.logic_start),
            });
        }
    }

    fn finish(self, line_index: &LineIndex) -> Vec<ExtractedUnit> {
        let mut out = Vec::with_capacity(self.completed.len());
        for raw in self.completed {
            let slice = &self.leaves[raw.leaf_start..raw.leaf_end];
            let leaf_count = slice.len() as u32;
            let (leaves, features, feature_counts) = if self.opts.retain_leaves {
                let (per_leaf, feats, counts) = featurize_leaves_with_counts(slice);
                (Some(per_leaf), feats, Some(counts))
            } else {
                (None, featurize_leaves_compact(slice), None)
            };
            let line_start = line_index.line_of(raw.byte_start);
            let line_end = line_index.line_of(raw.byte_end.saturating_sub(1).max(raw.byte_start));
            out.push(ExtractedUnit {
                name: raw.name,
                byte_start: raw.byte_start,
                byte_end: raw.byte_end,
                line_start,
                line_end,
                leaf_count,
                logic_nodes: raw.logic_nodes,
                features,
                leaves,
                feature_counts,
            });
        }
        out
    }

    fn infer_name(&self, explicit: Option<&str>, fallback_line_offset: u32) -> String {
        if let Some(name) = explicit {
            if let Some(cls) = self.class_name_stack.last() {
                return format!("{cls}.{name}");
            }
            return name.to_string();
        }
        if let Some(hint) = self.name_hint_stack.last() {
            if let Some(cls) = self.class_name_stack.last() {
                return format!("{cls}.{hint}");
            }
            return hint.clone();
        }
        format!("<anonymous@{fallback_line_offset}>")
    }
}

fn property_key_name(key: &PropertyKey<'_>) -> Option<String> {
    match key {
        PropertyKey::StaticIdentifier(id) => Some(id.name.as_str().to_string()),
        PropertyKey::PrivateIdentifier(id) => Some(format!("#{}", id.name.as_str())),
        PropertyKey::StringLiteral(s) => s.value.as_str().map(|v| v.to_string()),
        PropertyKey::NumericLiteral(n) => Some(n.value.to_string()),
        _ => None,
    }
}

fn jsx_name_string(name: &JSXElementName<'_>) -> String {
    match name {
        JSXElementName::Identifier(id) => id.name.as_str().to_string(),
        JSXElementName::IdentifierReference(id) => id.name.as_str().to_string(),
        JSXElementName::NamespacedName(ns) => {
            format!("{}:{}", ns.namespace.name.as_str(), ns.name.name.as_str())
        }
        JSXElementName::MemberExpression(me) => jsx_member_string(me),
        JSXElementName::ThisExpression(_) => "this".to_string(),
    }
}

fn jsx_member_string(me: &JSXMemberExpression<'_>) -> String {
    let obj = match &me.object {
        JSXMemberExpressionObject::IdentifierReference(id) => id.name.as_str().to_string(),
        JSXMemberExpressionObject::MemberExpression(inner) => jsx_member_string(inner),
        JSXMemberExpressionObject::ThisExpression(_) => "this".to_string(),
    };
    format!("{obj}.{}", me.property.name.as_str())
}

fn binary_op_label(op: BinaryOperator) -> &'static str {
    match op {
        BinaryOperator::Equality => "#==#",
        BinaryOperator::Inequality => "#!=#",
        BinaryOperator::StrictEquality => "#===#",
        BinaryOperator::StrictInequality => "#!==#",
        BinaryOperator::LessThan => "#<#",
        BinaryOperator::LessEqualThan => "#<=#",
        BinaryOperator::GreaterThan => "#>#",
        BinaryOperator::GreaterEqualThan => "#>=#",
        BinaryOperator::Addition => "#+#",
        BinaryOperator::Subtraction => "#-#",
        BinaryOperator::Multiplication => "#*#",
        BinaryOperator::Division => "#/#",
        BinaryOperator::Remainder => "#%#",
        BinaryOperator::Exponential => "#**#",
        BinaryOperator::ShiftLeft => "#<<#",
        BinaryOperator::ShiftRight => "#>>#",
        BinaryOperator::ShiftRightZeroFill => "#>>>#",
        BinaryOperator::BitwiseOR => "#|#",
        BinaryOperator::BitwiseXOR => "#^#",
        BinaryOperator::BitwiseAnd => "#&#",
        BinaryOperator::In => "#in#",
        BinaryOperator::Instanceof => "#instanceof#",
    }
}

fn logical_op_label(op: LogicalOperator) -> &'static str {
    match op {
        LogicalOperator::And => "#&&#",
        LogicalOperator::Or => "#||#",
        LogicalOperator::Coalesce => "#??#",
    }
}

fn assign_op_label(op: AssignmentOperator) -> &'static str {
    match op {
        AssignmentOperator::Assign => "#=#",
        AssignmentOperator::Addition => "#+=#",
        AssignmentOperator::Subtraction => "#-=#",
        AssignmentOperator::Multiplication => "#*=#",
        AssignmentOperator::Division => "#/=#",
        AssignmentOperator::Remainder => "#%=#",
        AssignmentOperator::LogicalAnd => "#&&=#",
        AssignmentOperator::LogicalOr => "#||=#",
        AssignmentOperator::LogicalNullish => "#??=#",
        _ => "#op=#",
    }
}

fn unary_op_label(op: UnaryOperator) -> &'static str {
    match op {
        UnaryOperator::LogicalNot => "!#",
        UnaryOperator::UnaryNegation => "-#",
        UnaryOperator::UnaryPlus => "+#",
        UnaryOperator::BitwiseNot => "~#",
        UnaryOperator::Typeof => "typeof#",
        UnaryOperator::Void => "void#",
        UnaryOperator::Delete => "delete#",
    }
}

impl<'a> Visit<'a> for FileCollector<'a> {
    // --- Strip TypeScript type-only syntax so structural matching tracks runtime logic ---
    fn visit_ts_type_annotation(&mut self, _it: &TSTypeAnnotation<'a>) {}
    fn visit_ts_type_parameter_declaration(&mut self, _it: &TSTypeParameterDeclaration<'a>) {}
    fn visit_ts_type_parameter_instantiation(&mut self, _it: &TSTypeParameterInstantiation<'a>) {}
    fn visit_ts_interface_declaration(&mut self, _it: &TSInterfaceDeclaration<'a>) {}
    fn visit_ts_type_alias_declaration(&mut self, _it: &TSTypeAliasDeclaration<'a>) {}

    fn visit_ts_as_expression(&mut self, it: &TSAsExpression<'a>) {
        self.visit_expression(&it.expression);
    }

    fn visit_ts_satisfies_expression(&mut self, it: &TSSatisfiesExpression<'a>) {
        self.visit_expression(&it.expression);
    }

    fn visit_ts_non_null_expression(&mut self, it: &TSNonNullExpression<'a>) {
        self.visit_expression(&it.expression);
    }

    // --- Class context for nicer method names ---
    fn visit_class(&mut self, it: &Class<'a>) {
        let pushed = if let Some(ref id) = it.id {
            self.class_name_stack.push(id.name.as_str().to_string());
            true
        } else {
            false
        };
        walk::walk_class(self, it);
        if pushed {
            self.class_name_stack.pop();
        }
    }

    // --- Searchable unit boundaries ---
    fn visit_function(&mut self, it: &Function<'a>, flags: ScopeFlags) {
        if it.body.is_none() {
            return;
        }
        let explicit = it.id.as_ref().map(|id| id.name.as_str());
        let name = self.infer_name(explicit, it.span.start);
        let pending = self.begin_unit(name, it.span);

        let label = if it.r#async { "async_fn(#)#" } else { "fn(#)#" };
        self.push_ancestor(label, None);
        walk::walk_function(self, it, flags);
        self.pop_ancestor();

        self.end_unit(pending);
    }

    fn visit_arrow_function_expression(&mut self, it: &ArrowFunctionExpression<'a>) {
        let name = self.infer_name(None, it.span.start);
        let pending = self.begin_unit(name, it.span);

        let label = if it.r#async { "async(#)=>#" } else { "(#)=>#" };
        self.push_ancestor(label, None);
        walk::walk_arrow_function_expression(self, it);
        self.pop_ancestor();

        self.end_unit(pending);
    }

    fn visit_method_definition(&mut self, it: &MethodDefinition<'a>) {
        let key_name = property_key_name(&it.key);
        if let Some(ref k) = key_name {
            self.name_hint_stack.push(k.clone());
        }
        walk::walk_method_definition(self, it);
        if key_name.is_some() {
            self.name_hint_stack.pop();
        }
    }

    fn visit_variable_declarator(&mut self, it: &VariableDeclarator<'a>) {
        let hint = match &it.id {
            BindingPattern::BindingIdentifier(id) => Some(id.name.as_str().to_string()),
            _ => None,
        };
        if let Some(ref h) = hint {
            self.name_hint_stack.push(h.clone());
        }
        self.push_ancestor("var#=#", None);
        walk::walk_variable_declarator(self, it);
        self.pop_ancestor();
        if hint.is_some() {
            self.name_hint_stack.pop();
        }
    }

    fn visit_object_property(&mut self, it: &ObjectProperty<'a>) {
        let key_name = property_key_name(&it.key);
        if let Some(ref k) = key_name {
            self.name_hint_stack.push(k.clone());
        }
        self.push_ancestor("#:#", None);
        if let Some(ref k) = key_name {
            self.push_leaf(k.clone(), it.key.span(), None);
        } else {
            self.visit_property_key(&it.key);
        }
        self.visit_expression(&it.value);
        self.pop_ancestor();
        if key_name.is_some() {
            self.name_hint_stack.pop();
        }
    }

    // --- Control flow & expressions ---
    fn visit_if_statement(&mut self, it: &IfStatement<'a>) {
        self.logic_counter += 1;
        let label = if it.alternate.is_some() { "if(#)#else#" } else { "if(#)#" };
        self.push_ancestor(label, None);
        walk::walk_if_statement(self, it);
        self.pop_ancestor();
    }

    fn visit_try_statement(&mut self, it: &TryStatement<'a>) {
        self.logic_counter += 1;
        let label = match (it.handler.is_some(), it.finalizer.is_some()) {
            (true, true) => "try#catch#finally#",
            (true, false) => "try#catch#",
            (false, true) => "try#finally#",
            (false, false) => "try#",
        };
        self.push_ancestor(label, None);
        walk::walk_try_statement(self, it);
        self.pop_ancestor();
    }

    fn visit_catch_clause(&mut self, it: &CatchClause<'a>) {
        self.logic_counter += 1;
        self.push_ancestor("catch(#)#", None);
        walk::walk_catch_clause(self, it);
        self.pop_ancestor();
    }

    fn visit_for_statement(&mut self, it: &ForStatement<'a>) {
        self.logic_counter += 1;
        self.push_ancestor("for(#;#;#)#", None);
        walk::walk_for_statement(self, it);
        self.pop_ancestor();
    }

    fn visit_for_of_statement(&mut self, it: &ForOfStatement<'a>) {
        self.logic_counter += 1;
        let label = if it.r#await { "for_await(#of#)#" } else { "for(#of#)#" };
        self.push_ancestor(label, None);
        walk::walk_for_of_statement(self, it);
        self.pop_ancestor();
    }

    fn visit_for_in_statement(&mut self, it: &ForInStatement<'a>) {
        self.logic_counter += 1;
        self.push_ancestor("for(#in#)#", None);
        walk::walk_for_in_statement(self, it);
        self.pop_ancestor();
    }

    fn visit_while_statement(&mut self, it: &WhileStatement<'a>) {
        self.logic_counter += 1;
        self.push_ancestor("while(#)#", None);
        walk::walk_while_statement(self, it);
        self.pop_ancestor();
    }

    fn visit_do_while_statement(&mut self, it: &DoWhileStatement<'a>) {
        self.logic_counter += 1;
        self.push_ancestor("do#while(#)", None);
        walk::walk_do_while_statement(self, it);
        self.pop_ancestor();
    }

    fn visit_switch_statement(&mut self, it: &SwitchStatement<'a>) {
        self.logic_counter += 1;
        self.push_ancestor("switch(#)#", None);
        walk::walk_switch_statement(self, it);
        self.pop_ancestor();
    }

    fn visit_switch_case(&mut self, it: &SwitchCase<'a>) {
        let label = if it.test.is_some() { "case#:#" } else { "default:#" };
        self.push_ancestor(label, None);
        walk::walk_switch_case(self, it);
        self.pop_ancestor();
    }

    fn visit_return_statement(&mut self, it: &ReturnStatement<'a>) {
        self.logic_counter += 1;
        self.push_ancestor("return#", None);
        walk::walk_return_statement(self, it);
        self.pop_ancestor();
    }

    fn visit_throw_statement(&mut self, it: &ThrowStatement<'a>) {
        self.logic_counter += 1;
        self.push_ancestor("throw#", None);
        walk::walk_throw_statement(self, it);
        self.pop_ancestor();
    }

    fn visit_await_expression(&mut self, it: &AwaitExpression<'a>) {
        self.logic_counter += 1;
        self.push_ancestor("await#", None);
        walk::walk_await_expression(self, it);
        self.pop_ancestor();
    }

    fn visit_call_expression(&mut self, it: &CallExpression<'a>) {
        self.logic_counter += 1;
        self.push_ancestor("#(#)", None);
        walk::walk_call_expression(self, it);
        self.pop_ancestor();
    }

    fn visit_new_expression(&mut self, it: &NewExpression<'a>) {
        self.logic_counter += 1;
        self.push_ancestor("new#(#)", None);
        walk::walk_new_expression(self, it);
        self.pop_ancestor();
    }

    fn visit_static_member_expression(&mut self, it: &StaticMemberExpression<'a>) {
        let prop = it.property.name.as_str().to_string();
        self.push_ancestor("#.#", Some(prop.clone()));
        self.visit_expression(&it.object);
        self.push_leaf(prop, it.property.span, None);
        self.pop_ancestor();
    }

    fn visit_computed_member_expression(&mut self, it: &ComputedMemberExpression<'a>) {
        self.push_ancestor("#[#]", None);
        walk::walk_computed_member_expression(self, it);
        self.pop_ancestor();
    }

    fn visit_binary_expression(&mut self, it: &BinaryExpression<'a>) {
        self.push_ancestor(binary_op_label(it.operator), None);
        walk::walk_binary_expression(self, it);
        self.pop_ancestor();
    }

    fn visit_logical_expression(&mut self, it: &LogicalExpression<'a>) {
        self.logic_counter += 1;
        self.push_ancestor(logical_op_label(it.operator), None);
        walk::walk_logical_expression(self, it);
        self.pop_ancestor();
    }

    fn visit_conditional_expression(&mut self, it: &ConditionalExpression<'a>) {
        self.logic_counter += 1;
        self.push_ancestor("#?#:#", None);
        walk::walk_conditional_expression(self, it);
        self.pop_ancestor();
    }

    fn visit_assignment_expression(&mut self, it: &AssignmentExpression<'a>) {
        self.push_ancestor(assign_op_label(it.operator), None);
        walk::walk_assignment_expression(self, it);
        self.pop_ancestor();
    }

    fn visit_unary_expression(&mut self, it: &UnaryExpression<'a>) {
        self.push_ancestor(unary_op_label(it.operator), None);
        walk::walk_unary_expression(self, it);
        self.pop_ancestor();
    }

    fn visit_update_expression(&mut self, it: &UpdateExpression<'a>) {
        let label = match it.operator {
            UpdateOperator::Increment => "#++",
            UpdateOperator::Decrement => "#--",
        };
        self.push_ancestor(label, None);
        walk::walk_update_expression(self, it);
        self.pop_ancestor();
    }

    fn visit_array_expression(&mut self, it: &ArrayExpression<'a>) {
        self.push_ancestor("[#]", None);
        walk::walk_array_expression(self, it);
        self.pop_ancestor();
    }

    fn visit_object_expression(&mut self, it: &ObjectExpression<'a>) {
        self.push_ancestor("{#}", None);
        walk::walk_object_expression(self, it);
        self.pop_ancestor();
    }

    fn visit_spread_element(&mut self, it: &SpreadElement<'a>) {
        self.push_ancestor("...#", None);
        walk::walk_spread_element(self, it);
        self.pop_ancestor();
    }

    fn visit_jsx_opening_element(&mut self, it: &JSXOpeningElement<'a>) {
        let tag = jsx_name_string(&it.name);
        self.push_ancestor("<#>", None);
        self.push_leaf(format!("<{tag}>"), it.name.span(), None);
        for attr in &it.attributes {
            self.visit_jsx_attribute_item(attr);
        }
        self.pop_ancestor();
    }

    fn visit_jsx_attribute(&mut self, it: &JSXAttribute<'a>) {
        let attr_name = match &it.name {
            JSXAttributeName::Identifier(id) => id.name.as_str().to_string(),
            JSXAttributeName::NamespacedName(ns) => {
                format!("{}:{}", ns.namespace.name.as_str(), ns.name.name.as_str())
            }
        };
        self.push_ancestor("attr=#", None);
        self.push_leaf(attr_name, it.name.span(), None);
        if let Some(ref val) = it.value {
            self.visit_jsx_attribute_value(val);
        }
        self.pop_ancestor();
    }

    // --- Leaves: identifiers & literals ---
    fn visit_identifier_reference(&mut self, it: &IdentifierReference<'a>) {
        let sym_opt = it
            .reference_id
            .get()
            .and_then(|rid| self.scoping.get_reference(rid).symbol_id());

        if let Some(sym_id) = sym_opt
            && self.is_local_symbol(sym_id)
        {
            self.push_leaf("#VAR".to_string(), it.span, Some(sym_id.index() as u32));
            return;
        }
        self.push_leaf(it.name.as_str().to_string(), it.span, None);
    }

    fn visit_binding_identifier(&mut self, it: &BindingIdentifier<'a>) {
        if let Some(sym_id) = it.symbol_id.get()
            && self.is_local_symbol(sym_id)
        {
            self.push_leaf("#VAR".to_string(), it.span, Some(sym_id.index() as u32));
            return;
        }
        self.push_leaf(it.name.as_str().to_string(), it.span, None);
    }

    fn visit_string_literal(&mut self, it: &StringLiteral<'a>) {
        let tok = match it.value.as_str() {
            Some(s) if s.len() <= 24 && !s.contains('\n') => format!("\"{s}\""),
            _ => "#STR".to_string(),
        };
        self.push_leaf(tok, it.span, None);
    }

    fn visit_numeric_literal(&mut self, it: &NumericLiteral<'a>) {
        let tok = it
            .raw
            .as_ref()
            .map(|r| r.as_str().to_string())
            .unwrap_or_else(|| it.value.to_string());
        self.push_leaf(tok, it.span, None);
    }

    fn visit_boolean_literal(&mut self, it: &BooleanLiteral) {
        self.push_leaf(if it.value { "true" } else { "false" }.to_string(), it.span, None);
    }

    fn visit_null_literal(&mut self, it: &NullLiteral) {
        self.push_leaf("null".to_string(), it.span, None);
    }

    fn visit_this_expression(&mut self, it: &ThisExpression) {
        self.push_leaf("this".to_string(), it.span, None);
    }

    fn visit_template_literal(&mut self, it: &TemplateLiteral<'a>) {
        self.push_ancestor("tpl_str", None);
        for expr in &it.expressions {
            self.visit_expression(expr);
        }
        if it.expressions.is_empty() {
            self.push_leaf("#STR".to_string(), it.span, None);
        }
        self.pop_ancestor();
    }
}
