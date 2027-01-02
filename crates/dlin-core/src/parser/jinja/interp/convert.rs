//! Conversion from minijinja's AST to dlin's IR.
//!
//! This is the only module that uses minijinja's `unstable_machinery` API,
//! which has no semver guarantee. The minijinja version is pinned exactly;
//! when it is updated, this module and the interpreter tests are where
//! changes show up. Every AST variant is matched explicitly so that a new
//! variant fails to compile instead of being ignored.

use std::borrow::Cow;
use std::sync::Arc;

use minijinja::machinery::{Token, ast};
use minijinja::syntax::SyntaxConfig;

use super::ir::{
    Arg, BinOp, Call, Expr, ExprKind, MacroDef, SourceId, Span, Stmt, Target, Template, UnaryOp,
};

/// Why a template could not be parsed.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct ParseFailure {
    /// 1-based line of the error, when known.
    pub(crate) line: Option<u32>,
}

/// Parse a template and convert it to IR.
pub(crate) fn parse_template(source: &str, id: SourceId) -> Result<Template, ParseFailure> {
    let source = normalize_tag_whitespace(source).map_err(ParseFailure::from)?;
    parse_dbt_syntax(&source, id, BlockSet::Template)
}

pub(super) enum VarTemplateParseError {
    Budget,
    Syntax(ParseFailure),
}

/// Bound the parser input and the size of the AST before converting it.
/// MiniJinja also limits recursive syntax, but a flat token sequence can
/// still produce a deep tree (for example a chain of binary operators).
pub(super) fn parse_var_template(
    source: &str,
    available_tokens: usize,
) -> Result<(Template, usize), VarTemplateParseError> {
    const MAX_BYTES: usize = 16 * 1024;
    if source.len() > MAX_BYTES {
        return Err(VarTemplateParseError::Budget);
    }
    let source = normalize_tag_whitespace(source).map_err(|_| VarTemplateParseError::Budget)?;
    let mut token_count = 0;
    for token in minijinja::machinery::tokenize(&source, false, SyntaxConfig::default()) {
        if token_count == available_tokens {
            return Err(VarTemplateParseError::Budget);
        }
        token.map_err(|error| {
            VarTemplateParseError::Syntax(ParseFailure {
                line: error.line().and_then(|line| u32::try_from(line).ok()),
            })
        })?;
        token_count += 1;
    }
    let template = parse_dbt_syntax(&source, SourceId::VarTemplate, BlockSet::Template)
        .map_err(VarTemplateParseError::Syntax)?;
    Ok((template, token_count))
}

/// Parse a macro file and convert it to IR.
///
/// Besides macros, a macro file may hold dbt's other definition blocks,
/// which dbt Fusion parses as macros:
///
/// - `{% test name(args) %}...{% endtest %}` defines the generic test macro
///   `test_name`.
/// - `{% materialization name, adapter='x' %}...{% endmaterialization %}`
///   defines `materialization_name_x` (`default` when no adapter is given),
///   a macro without parameters.
pub(crate) fn parse_macro_file(source: &str, id: SourceId) -> Result<Template, ParseFailure> {
    let source = normalize_tag_whitespace(source).map_err(ParseFailure::from)?;
    parse_dbt_syntax(&source, id, BlockSet::MacroFile)
}

/// Which dbt blocks a source may define.
#[derive(Clone, Copy, PartialEq, Eq)]
enum BlockSet {
    Template,
    MacroFile,
}

/// The function a `{% do %}` tag's expressions are wrapped in when the
/// source is rewritten. dbt Fusion accepts any expression in the tag
/// (`{% do log(x) if cond %}`), minijinja only a call; the converter
/// unwraps the call again.
const DO_EXPR: &str = "__dlin_do_expr";

/// Parse a source with the syntax dbt Fusion accepts and minijinja does not.
///
/// The source is parsed as written first. Only when that fails are the tags
/// of dbt's blocks and of `do` rewritten to syntax minijinja knows (see
/// [`rewrite_tags`]), and the result parsed instead.
fn parse_dbt_syntax(
    source: &str,
    id: SourceId,
    blocks: BlockSet,
) -> Result<Template, ParseFailure> {
    let error = match parse_with_offsets(source, id, OffsetMap::default(), false) {
        Ok(template) => return Ok(template),
        Err(error) => error,
    };
    match rewrite_tags(source, blocks) {
        Some((rewritten, offsets)) => parse_with_offsets(&rewritten, id, offsets, true),
        None => Err(error),
    }
}

fn parse_with_offsets(
    source: &str,
    id: SourceId,
    offsets: OffsetMap,
    wrapped_do: bool,
) -> Result<Template, ParseFailure> {
    let stmt = minijinja::machinery::parse(source, "<template>", SyntaxConfig::default()).map_err(
        |error| ParseFailure {
            line: error.line().and_then(|line| u32::try_from(line).ok()),
        },
    )?;
    let converter = Converter {
        source: id,
        offsets,
        wrapped_do,
    };
    let body = match &stmt {
        ast::Stmt::Template(template) => converter.stmts(&template.children),
        other => vec![converter.stmt(other)],
    };
    Ok(Template { body })
}

fn is_unicode_space(c: char) -> bool {
    !c.is_ascii() && c.is_whitespace()
}

/// The work [`normalize_tag_whitespace`] did not finish within its budget.
#[derive(Debug)]
struct NormalizeBudget {
    /// 1-based line of the whitespace it stopped at.
    line: u32,
}

impl From<NormalizeBudget> for ParseFailure {
    fn from(budget: NormalizeBudget) -> Self {
        ParseFailure {
            line: Some(budget.line),
        }
    }
}

/// Replace the non-ASCII whitespace between the tokens of tags with ASCII
/// spaces of the same byte length, so offsets and lines do not change.
///
/// dbt Fusion's lexer skips any Unicode whitespace between the tokens of a
/// tag (`{{<NBSP>relation }}`); minijinja's skips ASCII whitespace only and
/// fails on the character. Each failure the tokenizer reports at such a
/// character inside a tag is replaced, together with the whitespace after
/// it up to the next token, so text outside tags and in strings, which the
/// tokenizer never fails on, is kept. Both recognize the
/// delimiters of raw blocks with ASCII whitespace only, so a replacement
/// that would make a tag open a raw block is not made, and the source fails
/// to parse as it does in dbt Fusion.
///
/// After a replacement, tokenizing resumes at the start of the tag that
/// failed, where the tokenizer is at the top level of the template again.
/// The bytes tokenized in all are bounded in proportion to the source, and
/// a source that needs more is reported as not analysed rather than taking
/// quadratic time.
fn normalize_tag_whitespace(source: &str) -> Result<Cow<'_, str>, NormalizeBudget> {
    if !source.chars().any(is_unicode_space) {
        return Ok(Cow::Borrowed(source));
    }
    let budget = source.len().saturating_mul(8).saturating_add(1024);
    let mut spent = 0usize;
    let mut text = source.to_string();
    let mut resume = 0usize;
    // Whether the tag at a start offset reads as a raw tag. Replacing its
    // whitespace does not change that, so it is decided once per tag.
    let mut raw_tag: Option<(usize, bool)> = None;
    loop {
        let mut open = None;
        let mut failure = None;
        for token in minijinja::machinery::tokenize(&text[resume..], false, SyntaxConfig::default())
        {
            match token {
                Ok((Token::BlockStart | Token::VariableStart, span)) => {
                    open = Some(resume + span.start_offset as usize);
                }
                Ok((Token::BlockEnd | Token::VariableEnd, _)) => open = None,
                Ok(_) => {}
                Err(error) => {
                    failure = error.range().map(|range| resume + range.start);
                    break;
                }
            }
        }
        // Only a failure inside a tag at a Unicode space is recovered.
        let (Some(at), Some(tag)) = (failure, open) else {
            break;
        };
        let Some(c) = text.get(at..).and_then(|rest| rest.chars().next()) else {
            break;
        };
        if !is_unicode_space(c) {
            break;
        }
        let is_raw = match raw_tag {
            Some((start, is_raw)) if start == tag => is_raw,
            _ => {
                let is_raw = is_raw_tag(&text[tag..]);
                raw_tag = Some((tag, is_raw));
                is_raw
            }
        };
        if is_raw {
            break;
        }
        spent = spent.saturating_add(at - resume + 1);
        if spent > budget {
            let line = text[..at].matches('\n').count() + 1;
            return Err(NormalizeBudget {
                line: u32::try_from(line).unwrap_or(u32::MAX),
            });
        }
        // The whitespace between two tokens is replaced in one round; ASCII
        // whitespace, including newlines, stays as written.
        let run: usize = text[at..]
            .chars()
            .take_while(|c| c.is_whitespace())
            .map(char::len_utf8)
            .sum();
        let replaced: String = text[at..at + run]
            .chars()
            .flat_map(|c| {
                let width = if c.is_ascii() { 0 } else { c.len_utf8() };
                std::iter::repeat_n(' ', width).chain(c.is_ascii().then_some(c))
            })
            .collect();
        text.replace_range(at..at + run, &replaced);
        resume = tag;
    }
    Ok(Cow::Owned(text))
}

/// Whether `tag`, which starts at the opening of a tag, reads as
/// `{% raw %}` once its whitespace is ASCII. A failure inside such a tag is
/// at its whitespace, which is not replaced.
fn is_raw_tag(tag: &str) -> bool {
    let is_space = |c: char| c.is_whitespace();
    let Some(rest) = tag.strip_prefix("{%") else {
        return false;
    };
    let rest = rest.strip_prefix(['-', '+']).unwrap_or(rest);
    let Some(rest) = rest.trim_start_matches(is_space).strip_prefix("raw") else {
        return false;
    };
    let rest = rest.trim_start_matches(is_space);
    let rest = rest.strip_prefix(['-', '+']).unwrap_or(rest);
    rest.starts_with("%}")
}

type Tokens<'s> = [(Token<'s>, minijinja::machinery::Span)];

/// A block whose closing tag must match its opening one.
#[derive(Clone, Copy, PartialEq, Eq)]
enum Block {
    Macro,
    Call,
    Test,
    Materialization,
}

/// Rewrite tags dbt Fusion accepts and minijinja does not, returning the
/// rewritten source and how to map its offsets back:
///
/// - a `do` tag's expressions are wrapped in a call to [`DO_EXPR`];
/// - in a macro file, the tags of `test` and `materialization` blocks become
///   those of macros.
///
/// Only the tags the tokenizer reads are rewritten, not text in comments,
/// raw blocks or strings, and lines do not move. A tag that dbt Fusion
/// would reject is left as written, so the source still fails to parse.
/// `None` when nothing is rewritten.
fn rewrite_tags(source: &str, blocks: BlockSet) -> Option<(String, OffsetMap)> {
    let tokens = minijinja::machinery::tokenize(source, false, SyntaxConfig::default())
        .collect::<Result<Vec<_>, _>>()
        .ok()?;
    let mut replacements: Vec<(std::ops::Range<u32>, String)> = Vec::new();
    let mut open: Vec<Block> = Vec::new();
    let macro_file = blocks == BlockSet::MacroFile;
    for (index, (token, _)) in tokens.iter().enumerate() {
        if !matches!(token, Token::BlockStart) {
            continue;
        }
        let Some((Token::Ident(keyword), keyword_span)) = tokens.get(index + 1) else {
            continue;
        };
        let keyword_range = keyword_span.start_offset..keyword_span.end_offset;
        let end = block_end(&tokens, index + 2)?;
        let closes = |block: Block, open: &mut Vec<Block>| open.pop() == Some(block);
        match *keyword {
            "do" => {
                if !is_do_expression(&tokens[index + 2..end]) {
                    return None;
                }
                // The whitespace after the keyword is replaced too, so the
                // first expression starts right after the inserted `(`. Its
                // newlines are kept before the `(` so that the expression and
                // what follows stay on their lines.
                let first = tokens[index + 2].1.start_offset;
                let space = &source[keyword_range.end as usize..first as usize];
                let newlines = "\n".repeat(space.matches('\n').count());
                replacements.push((
                    keyword_range.start..first,
                    format!("do{newlines} {DO_EXPR}("),
                ));
                let at = tokens[end].1.start_offset;
                replacements.push((at..at, ")".to_string()));
            }
            "macro" => open.push(Block::Macro),
            "call" => open.push(Block::Call),
            "endmacro" if !closes(Block::Macro, &mut open) => return None,
            "endcall" if !closes(Block::Call, &mut open) => return None,
            "test" if macro_file => {
                open.push(Block::Test);
                if let Some((Token::Ident(name), name_span)) = tokens.get(index + 2) {
                    replacements.push((keyword_range, "macro".to_string()));
                    replacements.push((
                        name_span.start_offset..name_span.end_offset,
                        format!("test_{name}"),
                    ));
                }
            }
            "materialization" if macro_file => {
                open.push(Block::Materialization);
                let Some((Token::Ident(name), _)) = tokens.get(index + 2) else {
                    return None;
                };
                let adapter = materialization_adapter(source, &tokens[index + 3..end])?;
                // The tag's arguments are dropped; the newlines in them are
                // kept so that lines do not move.
                let last = tokens[end - 1].1.end_offset;
                let replaced = &source[keyword_span.start_offset as usize..last as usize];
                let newlines = "\n".repeat(replaced.matches('\n').count());
                replacements.push((
                    keyword_span.start_offset..last,
                    format!("macro materialization_{name}_{adapter}(){newlines}"),
                ));
            }
            "endtest" if macro_file => {
                if !closes(Block::Test, &mut open) {
                    return None;
                }
                replacements.push((keyword_range, "endmacro".to_string()));
            }
            "endmaterialization" if macro_file => {
                if !closes(Block::Materialization, &mut open) {
                    return None;
                }
                replacements.push((keyword_range, "endmacro".to_string()));
            }
            _ => {}
        }
    }
    if replacements.is_empty() {
        return None;
    }

    let mut rewritten = String::with_capacity(source.len() + 16 * replacements.len());
    let mut offsets = OffsetMap::default();
    let mut copied = 0;
    for (range, replacement) in replacements {
        let (start, end) = (range.start as usize, range.end as usize);
        rewritten.push_str(&source[copied..start]);
        let rewritten_start = rewritten.len();
        rewritten.push_str(&replacement);
        offsets.edits.push(Edit {
            rewritten: to_u32(rewritten_start)..to_u32(rewritten.len()),
            original: range,
        });
        copied = end;
    }
    rewritten.push_str(&source[copied..]);
    Some((rewritten, offsets))
}

/// A snapshot that a SQL file defines in a `{% snapshot name %}` block.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct SnapshotBlock {
    pub(crate) name: String,
    /// The body of the block, with the macros of the file outside its
    /// snapshots. Everything else is blank, so lines and offsets are those
    /// of the file.
    pub(crate) source: String,
}

/// The snapshots a file defines, in order. Text outside the blocks belongs
/// to none of them, as in dbt. Fails when the file cannot be tokenized or
/// its blocks are not closed.
pub(crate) fn snapshot_blocks(source: &str) -> Result<Vec<SnapshotBlock>, ParseFailure> {
    let source = normalize_tag_whitespace(source).map_err(ParseFailure::from)?;
    let tokens = minijinja::machinery::tokenize(&source, false, SyntaxConfig::default())
        .collect::<Result<Vec<_>, _>>()
        .map_err(|error| ParseFailure {
            line: error.line().and_then(|line| u32::try_from(line).ok()),
        })?;
    let mut snapshots: Vec<(String, std::ops::Range<usize>)> = Vec::new();
    let mut macros: Vec<std::ops::Range<usize>> = Vec::new();
    // The snapshot or macro being read, with where its text starts.
    let mut snapshot: Option<(String, usize)> = None;
    let mut macro_start: Option<usize> = None;
    for (index, (token, span)) in tokens.iter().enumerate() {
        if !matches!(token, Token::BlockStart) {
            continue;
        }
        let Some((Token::Ident(keyword), _)) = tokens.get(index + 1) else {
            continue;
        };
        let failure = || ParseFailure {
            line: Some(u32::from(span.start_line)),
        };
        let tag_start = span.start_offset as usize;
        let tag_end = |from| {
            block_end(&tokens, from)
                .map(|end| tokens[end].1.end_offset as usize)
                .ok_or_else(failure)
        };
        match *keyword {
            "snapshot" => {
                let Some((Token::Ident(name), _)) = tokens.get(index + 2) else {
                    return Err(failure());
                };
                if snapshot.is_some() || macro_start.is_some() {
                    return Err(failure());
                }
                snapshot = Some((name.to_string(), tag_end(index + 3)?));
            }
            "endsnapshot" => {
                let (name, start) = snapshot.take().ok_or_else(failure)?;
                snapshots.push((name, start..tag_start));
            }
            "macro" if snapshot.is_none() => macro_start = macro_start.or(Some(tag_start)),
            "endmacro" if snapshot.is_none() => {
                let start = macro_start.take().ok_or_else(failure)?;
                macros.push(start..tag_end(index + 2)?);
            }
            _ => {}
        }
    }
    if snapshot.is_some() || macro_start.is_some() {
        return Err(ParseFailure { line: None });
    }
    Ok(snapshots
        .into_iter()
        .map(|(name, body)| SnapshotBlock {
            name,
            source: keep_ranges(&source, macros.iter().chain([&body])),
        })
        .collect())
}

/// `source` with everything outside `ranges` blank, keeping its newlines
/// and byte offsets.
fn keep_ranges<'r>(
    source: &str,
    ranges: impl Iterator<Item = &'r std::ops::Range<usize>> + Clone,
) -> String {
    let mut kept = String::with_capacity(source.len());
    for (at, c) in source.char_indices() {
        if c == '\n' || ranges.clone().any(|range| range.contains(&at)) {
            kept.push(c);
        } else {
            kept.extend(std::iter::repeat_n(' ', c.len_utf8()));
        }
    }
    kept
}

/// The index of the first block end at or after `from`.
fn block_end(tokens: &Tokens<'_>, from: usize) -> Option<usize> {
    (from..tokens.len()).find(|&i| matches!(tokens[i].0, Token::BlockEnd))
}

/// Whether the tokens of a `do` tag after the keyword are what dbt Fusion
/// reads there: one expression or several separated by commas, without a
/// trailing comma. Assignments and argument splats, which a call would
/// accept, are not expressions.
fn is_do_expression(tokens: &Tokens<'_>) -> bool {
    let mut depth = 0usize;
    let mut expecting = true;
    for (token, _) in tokens {
        match token {
            Token::ParenOpen | Token::BracketOpen | Token::BraceOpen => depth += 1,
            Token::ParenClose | Token::BracketClose | Token::BraceClose => {
                depth = depth.saturating_sub(1);
            }
            _ if depth > 0 => {}
            Token::Comma => {
                if expecting {
                    return false;
                }
                expecting = true;
                continue;
            }
            Token::Assign => return false,
            Token::Mul | Token::Pow if expecting => return false,
            _ => {}
        }
        expecting = false;
    }
    !expecting
}

/// The adapter of a materialization tag, read from the tokens after its
/// name as dbt Fusion reads them: comma-separated `default`,
/// `adapter='x'` (the last one wins) and `supported_languages=<expr>`.
/// `default` when no adapter is given; `None` when the tag is malformed or
/// the adapter cannot be part of a macro name.
fn materialization_adapter(source: &str, tokens: &Tokens<'_>) -> Option<String> {
    let mut adapter = "default".to_string();
    let mut rest = tokens;
    while !rest.is_empty() {
        let [(Token::Comma, _), after @ ..] = rest else {
            return None;
        };
        rest = match after {
            [(Token::Ident("default"), _), tail @ ..] => tail,
            [
                (Token::Ident("adapter"), _),
                (Token::Assign, _),
                (Token::Str(name), _),
                tail @ ..,
            ] => {
                adapter = (*name).to_string();
                tail
            }
            [
                (Token::Ident("adapter"), _),
                (Token::Assign, _),
                (Token::String(name), _),
                tail @ ..,
            ] => {
                adapter = name.to_string();
                tail
            }
            [
                (Token::Ident("supported_languages"), _),
                (Token::Assign, _),
                tail @ ..,
            ] => skip_expression(source, tail)?,
            _ => return None,
        };
    }
    let is_name = !adapter.is_empty()
        && adapter
            .chars()
            .all(|c| c.is_ascii_alphanumeric() || c == '_');
    is_name.then_some(adapter)
}

/// The tokens after one expression: up to the next comma outside brackets.
/// `None` when the tokens up to there are not an expression.
fn skip_expression<'a, 's>(source: &str, tokens: &'a Tokens<'s>) -> Option<&'a Tokens<'s>> {
    let mut depth = 0usize;
    let end = tokens
        .iter()
        .position(|(token, _)| {
            match token {
                Token::ParenOpen | Token::BracketOpen | Token::BraceOpen => depth += 1,
                Token::ParenClose | Token::BracketClose | Token::BraceClose => {
                    depth = depth.saturating_sub(1);
                }
                Token::Comma => return depth == 0,
                _ => {}
            }
            false
        })
        .unwrap_or(tokens.len());
    let (first, last) = (tokens.first()?, tokens[..end].last()?);
    let text = &source[first.1.start_offset as usize..last.1.end_offset as usize];
    let expression = format!("{{{{ {text} }}}}");
    minijinja::machinery::parse(&expression, "<expression>", SyntaxConfig::default()).ok()?;
    Some(&tokens[end..])
}

fn to_u32(offset: usize) -> u32 {
    u32::try_from(offset).unwrap_or(u32::MAX)
}

/// Maps byte offsets in a rewritten source back to the source as written.
/// Rewriting keeps the newlines of the text it replaces, so lines do not
/// move.
#[derive(Debug, Default)]
struct OffsetMap {
    /// The replaced ranges, in order.
    edits: Vec<Edit>,
}

#[derive(Debug)]
struct Edit {
    rewritten: std::ops::Range<u32>,
    original: std::ops::Range<u32>,
}

impl OffsetMap {
    /// The offset in the source as written. An offset inside a replacement
    /// maps into the text it replaced.
    fn original(&self, offset: u32) -> u32 {
        let before = self
            .edits
            .partition_point(|edit| edit.rewritten.end <= offset);
        if let Some(edit) = self.edits.get(before)
            && offset > edit.rewritten.start
        {
            let within = offset - edit.rewritten.start;
            return (edit.original.start + within).min(edit.original.end);
        }
        match before.checked_sub(1).map(|i| &self.edits[i]) {
            Some(edit) => offset - edit.rewritten.end + edit.original.end,
            None => offset,
        }
    }
}

struct Converter {
    source: SourceId,
    offsets: OffsetMap,
    /// Whether the source was rewritten, which wraps every `do` tag's
    /// expressions in a call to [`DO_EXPR`].
    wrapped_do: bool,
}

impl Converter {
    fn span(&self, span: minijinja::machinery::Span) -> Span {
        Span {
            source: self.source,
            line: u32::from(span.start_line),
            start: self.offsets.original(span.start_offset),
            end: self.offsets.original(span.end_offset),
        }
    }

    fn stmts(&self, stmts: &[ast::Stmt<'_>]) -> Vec<Stmt> {
        stmts.iter().map(|stmt| self.stmt(stmt)).collect()
    }

    fn stmt(&self, stmt: &ast::Stmt<'_>) -> Stmt {
        match stmt {
            ast::Stmt::Template(template) => Stmt::Unsupported {
                construct: "nested template",
                span: self.span(template.span()),
                exprs: Vec::new(),
                body: self.stmts(&template.children),
            },
            ast::Stmt::EmitExpr(emit) => Stmt::Emit(self.expr(&emit.expr)),
            ast::Stmt::EmitRaw(raw) => Stmt::Raw(Arc::from(raw.raw)),
            ast::Stmt::ForLoop(for_loop) => Stmt::For {
                target: self.target(&for_loop.target),
                iter: self.expr(&for_loop.iter),
                filter: for_loop.filter_expr.as_ref().map(|e| self.expr(e)),
                recursive: for_loop.recursive,
                body: self.stmts(&for_loop.body),
                else_body: self.stmts(&for_loop.else_body),
                span: self.span(for_loop.span()),
            },
            ast::Stmt::IfCond(cond) => Stmt::If {
                cond: self.expr(&cond.expr),
                then: self.stmts(&cond.true_body),
                otherwise: self.stmts(&cond.false_body),
            },
            ast::Stmt::WithBlock(with) => Stmt::With {
                assignments: with
                    .assignments
                    .iter()
                    .map(|(target, expr)| (self.target(target), self.expr(expr)))
                    .collect(),
                body: self.stmts(&with.body),
            },
            ast::Stmt::Set(set) => Stmt::Set {
                target: self.target(&set.target),
                expr: self.expr(&set.expr),
            },
            ast::Stmt::SetBlock(set) => Stmt::SetBlock {
                target: self.target(&set.target),
                filter: set.filter.as_ref().map(|e| self.expr(e)),
                body: self.stmts(&set.body),
            },
            ast::Stmt::AutoEscape(auto) => Stmt::AutoEscape {
                body: self.stmts(&auto.body),
            },
            ast::Stmt::FilterBlock(block) => Stmt::FilterBlock {
                filter: self.expr(&block.filter),
                body: self.stmts(&block.body),
            },
            ast::Stmt::Block(block) => Stmt::Unsupported {
                construct: "block",
                span: self.span(block.span()),
                exprs: Vec::new(),
                body: self.stmts(&block.body),
            },
            ast::Stmt::Import(import) => Stmt::Unsupported {
                construct: "import",
                span: self.span(import.span()),
                exprs: vec![self.expr(&import.expr)],
                body: Vec::new(),
            },
            ast::Stmt::FromImport(import) => Stmt::Unsupported {
                construct: "from import",
                span: self.span(import.span()),
                exprs: vec![self.expr(&import.expr)],
                body: Vec::new(),
            },
            ast::Stmt::Extends(extends) => Stmt::Unsupported {
                construct: "extends",
                span: self.span(extends.span()),
                exprs: vec![self.expr(&extends.name)],
                body: Vec::new(),
            },
            ast::Stmt::Include(include) => Stmt::Unsupported {
                construct: "include",
                span: self.span(include.span()),
                exprs: vec![self.expr(&include.name)],
                body: Vec::new(),
            },
            ast::Stmt::Macro(def) => Stmt::Macro(Arc::new(self.macro_def(def))),
            ast::Stmt::CallBlock(block) => Stmt::CallBlock {
                call: self.call(&block.call),
                caller: Arc::new(self.macro_def(&block.macro_decl)),
            },
            ast::Stmt::Continue(_) => Stmt::Continue,
            ast::Stmt::Break(_) => Stmt::Break,
            ast::Stmt::Do(do_stmt) => self.do_stmt(&do_stmt.call),
        }
    }

    /// A `do` tag. When the source was rewritten, its expressions are the
    /// arguments of the [`DO_EXPR`] call wrapped around them; several are an
    /// implied tuple, as dbt Fusion reads them.
    fn do_stmt(&self, call: &ast::Spanned<ast::Call<'_>>) -> Stmt {
        let is_wrapper =
            self.wrapped_do && matches!(&call.expr, ast::Expr::Var(var) if var.id == DO_EXPR);
        if !is_wrapper {
            let call = self.call(call);
            return Stmt::Do(Expr {
                span: call.span,
                kind: ExprKind::Call(call),
            });
        }
        // The rewriting wraps positional expressions only.
        let mut exprs: Vec<Expr> = self
            .args(&call.args)
            .into_iter()
            .map(Arg::into_expr)
            .collect();
        if exprs.len() == 1 {
            return Stmt::Do(exprs.pop().expect("one expression"));
        }
        let span = match (exprs.first(), exprs.last()) {
            (Some(first), Some(last)) => Span {
                end: last.span.end,
                ..first.span
            },
            _ => self.span(call.span()),
        };
        Stmt::Do(Expr {
            span,
            kind: ExprKind::Tuple(exprs),
        })
    }

    fn macro_def(&self, def: &ast::Spanned<ast::Macro<'_>>) -> MacroDef {
        let params = def
            .args
            .iter()
            .map(|arg| match arg {
                ast::Expr::Var(var) => Arc::from(var.id),
                // minijinja only accepts names as macro parameters.
                other => Arc::from(other.description()),
            })
            .collect();
        let defaults: Vec<Expr> = def.defaults.iter().map(|e| self.expr(e)).collect();
        let body = self.stmts(&def.body);
        let mut names = Vec::new();
        super::ir::collect_names(&body, &defaults, &mut names);
        names.sort();
        names.dedup();
        MacroDef {
            name: Arc::from(def.name),
            params,
            defaults,
            body,
            names,
        }
    }

    fn call(&self, call: &ast::Spanned<ast::Call<'_>>) -> Call {
        let callee = self.expr(&call.expr);
        let mut receiver = &callee;
        while let ExprKind::GetAttr { expr, .. } | ExprKind::GetItem { expr, .. } = &receiver.kind {
            receiver = expr;
        }
        let mut span = self.span(call.span());
        if receiver.span.start < span.start {
            span.start = receiver.span.start;
            span.line = receiver.span.line;
        }
        Call {
            callee: Box::new(callee),
            args: self.args(&call.args),
            span,
        }
    }

    fn args(&self, args: &[ast::CallArg<'_>]) -> Vec<Arg> {
        args.iter()
            .map(|arg| match arg {
                ast::CallArg::Pos(e) => Arg::Pos(self.expr(e)),
                ast::CallArg::Kwarg(name, e) => Arg::Kw(Arc::from(*name), self.expr(e)),
                ast::CallArg::PosSplat(e) => Arg::PosSplat(self.expr(e)),
                ast::CallArg::KwargSplat(e) => Arg::KwSplat(self.expr(e)),
            })
            .collect()
    }

    fn target(&self, expr: &ast::Expr<'_>) -> Target {
        match expr {
            ast::Expr::Var(var) => Target::Name(Arc::from(var.id)),
            ast::Expr::List(list) => {
                Target::Tuple(list.items.iter().map(|e| self.target(e)).collect())
            }
            ast::Expr::Tuple(tuple) => {
                Target::Tuple(tuple.items.iter().map(|e| self.target(e)).collect())
            }
            ast::Expr::GetAttr(attr) => Target::Attr {
                expr: self.expr(&attr.expr),
                name: Arc::from(attr.name),
            },
            other => Target::Unsupported(self.expr(other)),
        }
    }

    fn boxed(&self, expr: &ast::Expr<'_>) -> Box<Expr> {
        Box::new(self.expr(expr))
    }

    fn expr(&self, expr: &ast::Expr<'_>) -> Expr {
        let span = self.span(expr.span());
        let kind = match expr {
            ast::Expr::Var(var) => ExprKind::Var(Arc::from(var.id)),
            ast::Expr::Const(c) => ExprKind::Const(c.value.clone()),
            ast::Expr::Slice(slice) => ExprKind::Slice {
                expr: self.boxed(&slice.expr),
                start: slice.start.as_ref().map(|e| self.boxed(e)),
                stop: slice.stop.as_ref().map(|e| self.boxed(e)),
                step: slice.step.as_ref().map(|e| self.boxed(e)),
            },
            ast::Expr::UnaryOp(op) => ExprKind::Unary {
                op: match op.op {
                    ast::UnaryOpKind::Not => UnaryOp::Not,
                    ast::UnaryOpKind::Neg => UnaryOp::Neg,
                },
                expr: self.boxed(&op.expr),
            },
            ast::Expr::BinOp(op) => ExprKind::Binary {
                op: bin_op(op.op),
                left: self.boxed(&op.left),
                right: self.boxed(&op.right),
            },
            ast::Expr::Compare(cmp) => ExprKind::Compare {
                expr: self.boxed(&cmp.expr),
                ops: cmp
                    .ops
                    .iter()
                    .map(|op| (compare_op(op.op), self.expr(&op.expr)))
                    .collect(),
            },
            ast::Expr::IfExpr(if_expr) => ExprKind::IfExpr {
                test: self.boxed(&if_expr.test_expr),
                then: self.boxed(&if_expr.true_expr),
                otherwise: if_expr.false_expr.as_ref().map(|e| self.boxed(e)),
            },
            ast::Expr::Filter(filter) => ExprKind::Filter {
                name: Arc::from(filter.name),
                expr: filter.expr.as_ref().map(|e| self.boxed(e)),
                args: self.args(&filter.args),
            },
            ast::Expr::Test(test) => ExprKind::Test {
                name: Arc::from(test.name),
                expr: self.boxed(&test.expr),
                args: self.args(&test.args),
            },
            ast::Expr::GetAttr(attr) => {
                let expr = self.boxed(&attr.expr);
                return Expr {
                    span: Span {
                        start: expr.span.start,
                        line: expr.span.line,
                        ..span
                    },
                    kind: ExprKind::GetAttr {
                        expr,
                        name: Arc::from(attr.name),
                    },
                };
            }
            ast::Expr::GetItem(item) => ExprKind::GetItem {
                expr: self.boxed(&item.expr),
                subscript: self.boxed(&item.subscript_expr),
            },
            ast::Expr::Call(call) => {
                let call = self.call(call);
                return Expr {
                    span: call.span,
                    kind: ExprKind::Call(call),
                };
            }
            ast::Expr::List(list) => {
                ExprKind::List(list.items.iter().map(|e| self.expr(e)).collect())
            }
            ast::Expr::Tuple(tuple) => {
                ExprKind::Tuple(tuple.items.iter().map(|e| self.expr(e)).collect())
            }
            ast::Expr::Map(map) => ExprKind::Map(
                map.keys
                    .iter()
                    .zip(&map.values)
                    .map(|(k, v)| (self.expr(k), self.expr(v)))
                    .collect(),
            ),
        };
        Expr { kind, span }
    }
}

fn bin_op(op: ast::BinOpKind) -> BinOp {
    match op {
        ast::BinOpKind::Eq => BinOp::Eq,
        ast::BinOpKind::Ne => BinOp::Ne,
        ast::BinOpKind::Lt => BinOp::Lt,
        ast::BinOpKind::Lte => BinOp::Lte,
        ast::BinOpKind::Gt => BinOp::Gt,
        ast::BinOpKind::Gte => BinOp::Gte,
        ast::BinOpKind::ScAnd => BinOp::And,
        ast::BinOpKind::ScOr => BinOp::Or,
        ast::BinOpKind::Add => BinOp::Add,
        ast::BinOpKind::Sub => BinOp::Sub,
        ast::BinOpKind::Mul => BinOp::Mul,
        ast::BinOpKind::Div => BinOp::Div,
        ast::BinOpKind::FloorDiv => BinOp::FloorDiv,
        ast::BinOpKind::Rem => BinOp::Rem,
        ast::BinOpKind::Pow => BinOp::Pow,
        ast::BinOpKind::Concat => BinOp::Concat,
        ast::BinOpKind::In => BinOp::In,
    }
}

fn compare_op(op: ast::CompareOpKind) -> BinOp {
    match op {
        ast::CompareOpKind::Eq => BinOp::Eq,
        ast::CompareOpKind::Ne => BinOp::Ne,
        ast::CompareOpKind::Lt => BinOp::Lt,
        ast::CompareOpKind::Lte => BinOp::Lte,
        ast::CompareOpKind::Gt => BinOp::Gt,
        ast::CompareOpKind::Gte => BinOp::Gte,
        ast::CompareOpKind::In => BinOp::In,
        ast::CompareOpKind::NotIn => BinOp::NotIn,
    }
}
