use crate::{
  HashSet,
  expand::{
    brace,
    glob::{self, GlobOpts},
    markers,
  },
  state::{paths, vars::ShStr},
  varstr,
};
use std::{
  borrow::Cow,
  fmt::{Debug, Display},
  ops::Range,
  os::unix::fs::PermissionsExt,
  path::{Path, PathBuf},
  rc::Rc,
};

use bitflags::bitflags;
use bstr::ByteSlice;
use nix::sys::signal::Signal;

mod fuzzy;
pub(crate) use fuzzy::{
  FuzzyBuilder, fuzzy_best_match, fuzzy_match_score, is_subsequence, match_positions,
};
mod grid;
#[cfg(test)]
mod tests;

pub(crate) use fuzzy::{
  CandidateStream, FuzzyCompleter, FuzzySelector, ScoredCandidate, SelectorResponse,
};

pub(crate) use grid::GridCompleter;

use crate::readline::context::CmdKind;

use super::{
  super::state::meta::MetaTab,
  builtin::BUILTIN_NAMES,
  context::{self, CtxTk, CtxTkRule},
  editmode,
  eval::{execute, lex::Span},
  expand::{escape, var},
  key,
  keys::{self, KeyEvent as K},
  linebuf, shopt,
  state::{
    self, Shed,
    meta::Utility,
    vars::{VarFlags, VarKind},
  },
  try_var,
  util::{error::ShResult, guards, strops},
  write_term,
};

bitflags! {
  #[derive(Default, Debug, Clone, Copy, PartialEq, Eq, Hash)]
  pub struct CompFlags: u32 {
    const FILES    = 1 << 0;
    const DIRS     = 1 << 1;
    const CMDS     = 1 << 2;
    const USERS    = 1 << 3;
    const VARS     = 1 << 4;
    const JOBS     = 1 << 5;
    const ALIAS    = 1 << 6;
    const SIGNALS  = 1 << 7;
    const PRINT    = 1 << 8;
    const REMOVE   = 1 << 9;
    const BUILTINS = 1 << 10;
  }
  #[derive(Default, Debug, Clone, Copy, PartialEq, Eq, Hash)]
  pub struct CompOptFlags: u32 {
    const DEFAULT  = 0b0000_0000_0001;
    const DIRNAMES = 0b0000_0000_0010;
    const SPACE    = 0b0000_0000_0100;
    const FILENAMES   = 0b0000_0000_1000;
  }
}

#[derive(Default, Debug, Clone)]
pub(crate) struct CompOpts {
  pub func     : Option<ShStr>,
  pub wordlist : Option<Vec<ShStr>>,
  pub action   : Option<ShStr>,
  pub flags    : CompFlags,
  pub opt_flags: CompOptFlags,
}

#[derive(Debug, Clone, PartialEq, Eq)]
enum CompStrat {
  Var {
    prefix: String,
  },
  Tilde {
    prefix: String,
  },
  Builtin {
    prefix: String,
  },
  Command {
    prefix: String,
  },
  ExCommand {
    prefix: String,
  },
  Argument {
    path: String,
  },
  Files {
    path: String,
  },

  /// brace group element
  BraceItem {
    word     : String,
    item     : Range<usize>,
    group    : Range<usize>,
    word_span: Range<usize>,
    slots    : usize,
    siblings : Vec<String>,
  },

  /// Semantic dead end, nothing can meaningfully go here. Suggest a `;` so
  /// the user can move on (e.g. inside or right after a closed subshell).
  Separator,
  /// No completion at all (mid-comment, mid-operator, inside a heredoc body).
  Null,
}

impl CompStrat {
  pub(crate) fn resolve(tks: &[CtxTk], cursor_pos: usize) -> (Self, Range<usize>, usize) {
    // first check to see if it is a redirect target
    // if it is, we complete files.
    if let Some((idx, tok)) = tks
      .iter()
      .enumerate()
      .find(|(_, t)| !t.get_branch(cursor_pos).is_empty())
    {
      let after_redirect = tks[..idx]
        .iter()
        .rev()
        .find(|t| !matches!(t.class(), CtxTkRule::Separator))
        .is_some_and(|t| matches!(t.class(), CtxTkRule::Redirect));

      if after_redirect {
        return (
          Self::Files {
            path: tok.slice().to_string(),
          },
          tok.range(),
          tok
            .relative_cursor_pos(cursor_pos)
            .unwrap_or_else(|| tok.slice().to_str_lossy().len()),
        );
      }
    }

    // Cursor inside a token's span, complete what's currently being typed.
    let branch = tks.iter().find_map(|t| {
      let branch = t.get_branch(cursor_pos);

      (!branch.is_empty()).then_some(branch)
    });

    if let Some(mut branch) = branch {
      if let Some(res) = Self::from_brace_item(&branch, cursor_pos) {
        return res;
      }
      while let Some(node) = branch.pop() {
        let res = Self::from_leaf(node, cursor_pos);
        if res.0 == CompStrat::Null && !branch.is_empty() {
          continue;
        }
        return res;
      }
    }

    let Some(prev) = tks.iter().rfind(|t| t.range().end <= cursor_pos) else {
      let mut span = Span::default();
      span.set_range(cursor_pos, cursor_pos);
      return (
        Self::Command {
          prefix: String::new(),
        },
        cursor_pos..cursor_pos,
        0,
      );
    };
    (Self::from_predecessor(prev), cursor_pos..cursor_pos, 0)
  }

  /// Cursor is *inside* `leaf`. Returns the dispatch strategy *and* the span
  /// to replace when the candidate is selected.
  ///
  /// For Argument leaves: if the cursor is on a structurally-meaningful
  /// sub-token (`VarSub`, `Tilde`, `CmdSub`) we dispatch on that and the
  /// replacement targets just the sub-token's range, so `foo/$FL/bar`
  /// completing `$FL` to `$FLAKEPATH` produces `foo/$FLAKEPATH/bar`.
  /// Otherwise we treat the leaf as path-shaped and target the whole leaf;
  /// `complete_path` decides per-candidate whether to graft (preserving
  /// `$VAR`/`~` in the user's literal text) or wholesale-replace (for glob
  /// patterns where the literal text doesn't appear in the match).
  fn from_leaf(leaf: &CtxTk, cursor_pos: usize) -> (Self, Range<usize>, usize) {
    let prefix =
      String::from_utf8_lossy(leaf.prefix_from(cursor_pos).unwrap_or_default()).into_owned();
    let raw        = leaf.slice();
    let whole      = raw.to_str_lossy();
    let cursor_pos = leaf.relative_cursor_pos(cursor_pos);
    let strat = match leaf.class() {
      CtxTkRule::ValidCommand(kind) => match kind {
        CmdKind::Builtin => Self::Builtin { prefix },
        _ => Self::Command { prefix },
      },
      CtxTkRule::InvalidCommand | CtxTkRule::Keyword => Self::Command { prefix },

      CtxTkRule::InvalidExCommand | CtxTkRule::ValidExCommand => Self::ExCommand { prefix },

      CtxTkRule::AssignmentRight
      | CtxTkRule::ArrayLiteral
      | CtxTkRule::CmdSub
      | CtxTkRule::CmdLiteral
      | CtxTkRule::BacktickSub
      | CtxTkRule::ProcSubIn
      | CtxTkRule::ProcSubOut
      | CtxTkRule::DoubleString
      | CtxTkRule::SingleString
      | CtxTkRule::Argument
      | CtxTkRule::ArgumentFile
      | CtxTkRule::DollarString => Self::Argument {
        path: whole.to_string(),
      },
      CtxTkRule::Glob | CtxTkRule::Redirect => Self::Files {
        path: whole.to_string(),
      },
      CtxTkRule::Tilde => Self::Tilde { prefix },

      CtxTkRule::ParamName | CtxTkRule::ArithVar => Self::Var { prefix },

      // Everything else inside a leaf means "no useful completion here".
      CtxTkRule::Comment
      | CtxTkRule::Brace
      | CtxTkRule::BraceItem
      | CtxTkRule::Subshell
      | CtxTkRule::Arithmetic
      | CtxTkRule::VarSub
      | CtxTkRule::HistExp
      | CtxTkRule::Escape
      | CtxTkRule::Separator
      | CtxTkRule::ArithOp
      | CtxTkRule::ArithNumber
      | CtxTkRule::ParamPrefix
      | CtxTkRule::ParamIndex
      | CtxTkRule::ParamOp
      | CtxTkRule::ParamArg
      | CtxTkRule::AssignmentLeft
      | CtxTkRule::AssignmentOp
      | CtxTkRule::Operator
      | CtxTkRule::HereDocStart
      | CtxTkRule::HereDocBody
      | CtxTkRule::ExAddress
      | CtxTkRule::ExBang
      | CtxTkRule::ExPattern
      | CtxTkRule::HereDocEnd => Self::Null,
    };
    // VarSub/ParamName get a narrowed span (`${name`) so trailing param
    // expansion bits (`:-default`, `}`, etc.) are preserved on replace.
    (strat, leaf.range(), cursor_pos.unwrap_or(whole.len()))
  }

  /// A `BraceItem` leaf replaces only its own segment, but its candidates come
  /// from the word around it, so it needs both. `branch` runs from the
  /// enclosing word down to the leaf, deepest last.
  ///
  /// The returned cursor is relative to the word, matching what
  /// `complete_brace_item` indexes with.
  fn from_brace_item(branch: &[&CtxTk], cursor_pos: usize) -> Option<(Self, Range<usize>, usize)> {
    let leaf = branch.last()?;
    if !matches!(leaf.class(), CtxTkRule::BraceItem) {
      return None;
    }

    // A scalar assignment's right-hand side is not brace expanded -- `f=a{b,c}d`
    // stays literal, matching bash -- so completing an alternative there would
    // be offering to build an expansion that never happens. Array literals do
    // expand, and keep it.
    if branch
      .iter()
      .any(|node| matches!(node.class(), CtxTkRule::AssignmentRight))
    {
      return None;
    }

    let group = branch.get(branch.len().checked_sub(2)?)?;
    let word  = branch.first()?;
    let base  = word.range().start;

    let rebase = |r: Range<usize>| -> Option<Range<usize>> {
      Some(r.start.checked_sub(base)?..r.end.checked_sub(base)?)
    };

    let siblings = group
      .sub_tokens()
      .iter()
      .filter(|alt| alt.range() != leaf.range())
      .map(|alt| alt.slice().to_str_lossy().into_owned())
      .filter(|alt| !alt.is_empty())
      .collect::<Vec<String>>();

    Some((
      Self::BraceItem {
        word: word.slice().to_str_lossy().into_owned(),
        item: rebase(leaf.range())?,
        group: rebase(group.range())?,
        word_span: word.range(),
        slots: group.sub_tokens().len(),
        siblings,
      },
      // start of leaf to end of group
      leaf.range().start..group.range().end,
      cursor_pos.saturating_sub(base),
    ))
  }

  /// Cursor is *past* `prev` (in whitespace or at end of input). The prefix
  /// is empty; what comes next depends on what we just finished.
  fn from_predecessor(prev: &CtxTk) -> Self {
    let prefix = String::new();

    match prev.class() {
      // After a finished command/argument-position token, we're typing args.
      CtxTkRule::ValidCommand(_)
      | CtxTkRule::InvalidCommand
      | CtxTkRule::InvalidExCommand
      | CtxTkRule::ValidExCommand
      | CtxTkRule::Argument
      | CtxTkRule::ArgumentFile
      | CtxTkRule::CmdSub
      | CtxTkRule::CmdLiteral
      | CtxTkRule::BacktickSub
      | CtxTkRule::ProcSubIn
      | CtxTkRule::ProcSubOut
      | CtxTkRule::VarSub
      | CtxTkRule::Tilde
      | CtxTkRule::Glob
      | CtxTkRule::Brace
      | CtxTkRule::BraceItem
      | CtxTkRule::DoubleString
      | CtxTkRule::SingleString
      | CtxTkRule::DollarString
      | CtxTkRule::AssignmentRight
      | CtxTkRule::ArrayLiteral => Self::Argument {
        path: String::new(),
      },

      // After a separator or operator, we're at the start of a new segment.
      CtxTkRule::Separator | CtxTkRule::Operator | CtxTkRule::Keyword => Self::Command { prefix },

      // After a keyword (for/while/if/etc.) the next token is a command head.
      // TODO: split per-keyword once the cases matter (e.g. `for <var>`).
      // After a redirect we expect a file path.
      CtxTkRule::Redirect => Self::Files {
        path: String::new(),
      },

      // After a closed structural construct, semantically nothing follows
      // until a separator, suggest one.
      CtxTkRule::Subshell | CtxTkRule::Arithmetic => Self::Separator,

      // Past a comment / heredoc / odd internal-only class, no completion.
      CtxTkRule::Comment
      | CtxTkRule::HereDocStart
      | CtxTkRule::HereDocBody
      | CtxTkRule::HereDocEnd
      | CtxTkRule::HistExp
      | CtxTkRule::Escape
      | CtxTkRule::ArithOp
      | CtxTkRule::ArithNumber
      | CtxTkRule::ArithVar
      | CtxTkRule::ParamPrefix
      | CtxTkRule::ParamName
      | CtxTkRule::ParamIndex
      | CtxTkRule::ParamOp
      | CtxTkRule::ParamArg
      | CtxTkRule::AssignmentLeft
      | CtxTkRule::ExAddress
      | CtxTkRule::ExBang
      | CtxTkRule::ExPattern
      | CtxTkRule::AssignmentOp => Self::Null,
    }
  }
}

#[derive(Default, Debug, Clone)]
pub(crate) struct Candidate {
  content: String,
  weight : i32,
  desc   : Option<String>,
  id     : Option<usize>, // for stuff like history that cares about the original index
  chars  : Box<[char]>,   // for stuff like the fuzzy picker that wants to read this really fast
  /// Where to leave the cursor inside `content`, as a byte offset, for
  /// candidates that are not finished text. `None` leaves it at the end.
  cursor : Option<usize>,
}

impl Eq for Candidate {}

impl PartialEq for Candidate {
  fn eq(&self, other: &Self) -> bool {
    self.content == other.content
  }
}

impl PartialOrd for Candidate {
  fn partial_cmp(&self, other: &Self) -> Option<std::cmp::Ordering> {
    Some(self.cmp(other))
  }
}

impl Ord for Candidate {
  fn cmp(&self, other: &Self) -> std::cmp::Ordering {
    self.content.cmp(&other.content)
  }
}

impl From<PathBuf> for Candidate {
  fn from(value: PathBuf) -> Self {
    let path_raw = value.to_string_lossy().into_owned();
    let desc     = file_desc(&value);
    Self::new(path_raw, 0, Some(desc.to_str_lossy().into_owned()), None)
  }
}

impl From<String> for Candidate {
  fn from(value: String) -> Self {
    Self::new(value, 0, None, None)
  }
}

impl From<Cow<'_, str>> for Candidate {
  fn from(value: Cow<'_, str>) -> Self {
    Self::new(value.into_owned(), 0, None, None)
  }
}

impl From<ShStr> for Candidate {
  fn from(value: ShStr) -> Self {
    Self::new(value.to_str_lossy().into_owned(), 0, None, None)
  }
}

impl From<&ShStr> for Candidate {
  fn from(value: &ShStr) -> Self {
    Self::new(value.to_str_lossy().into_owned(), 0, None, None)
  }
}

impl From<Rc<Utility>> for Candidate {
  fn from(value: Rc<Utility>) -> Self {
    From::from(&*value)
  }
}

impl From<&state::meta::Utility> for Candidate {
  fn from(value: &state::meta::Utility) -> Self {
    Self::new(value.name().to_str_lossy().into_owned(), 0, None, None)
  }
}

impl From<state::meta::Utility> for Candidate {
  fn from(value: state::meta::Utility) -> Self {
    From::from(&value)
  }
}

impl From<&String> for Candidate {
  fn from(value: &String) -> Self {
    Self::new(value.into(), 0, None, None)
  }
}

impl From<&str> for Candidate {
  fn from(value: &str) -> Self {
    Self::new(value.into(), 0, None, None)
  }
}

impl From<&&str> for Candidate {
  fn from(value: &&str) -> Self {
    Self::from(*value)
  }
}

impl From<(usize, String)> for Candidate {
  fn from(value: (usize, String)) -> Self {
    Self::new(value.1, 0, None, Some(value.0))
  }
}

impl Display for Candidate {
  fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
    write!(f, "{}", self.content)
  }
}

impl AsRef<str> for Candidate {
  fn as_ref(&self) -> &str {
    &self.content
  }
}

impl std::ops::Deref for Candidate {
  type Target = str;
  fn deref(&self) -> &str {
    &self.content
  }
}

impl Candidate {
  pub(crate) fn new(content: String, weight: i32, desc: Option<String>, id: Option<usize>) -> Self {
    let chars = content.chars().collect();
    Self {
      content,
      weight,
      desc,
      id,
      chars,
      cursor: None,
    }
  }

  /// Cursor position for in-word completions
  pub(crate) fn with_cursor(mut self, at: usize) -> Self {
    self.cursor = Some(at);
    self
  }

  /// Byte offset the cursor should land on
  pub(crate) fn cursor_offset(&self) -> usize {
    self.cursor.unwrap_or(self.content.len())
  }
  pub(crate) fn is_match(&self, other: &str) -> bool {
    let ignore_case = shopt!(prompt.completion_ignore_case);
    if ignore_case {
      let other_lower = other.to_lowercase();
      let self_lower  = self.content.to_lowercase();
      self_lower.starts_with(&other_lower)
    } else {
      self.content.starts_with(other)
    }
  }
  pub(crate) fn chars(&self) -> &[char] {
    &self.chars
  }
  pub(crate) fn content(&self) -> &str {
    &self.content
  }
  pub(crate) fn desc(&self) -> Option<&str> {
    self.desc.as_deref()
  }
  pub(crate) fn id(&self) -> Option<usize> {
    self.id
  }
  pub(crate) fn weight(&self) -> i32 {
    self.weight
  }
  pub(crate) fn as_str(&self) -> &str {
    &self.content
  }
  pub(crate) fn with_desc(mut self, desc: &ShStr) -> Self {
    self.desc = Some(desc.to_str_lossy().into_owned());
    self
  }
  pub(crate) fn with_weight(mut self, weight: i32) -> Self {
    self.weight = weight;
    self
  }
  pub(crate) fn display(&self) -> String {
    let mut out   = String::with_capacity(self.content.len());
    let mut chars = self.content.chars();
    while let Some(ch) = chars.next() {
      if ch == '\\' {
        if let Some(next) = chars.next() {
          out.push(next);
        }
      } else {
        out.push(ch);
      }
    }
    out
  }

  pub(crate) fn strip_prefix(&self, prefix: &str) -> Option<String> {
    let ignore_case = shopt!(prompt.completion_ignore_case);
    if ignore_case {
      let old_len      = self.content.len();
      let prefix_lower = prefix.to_lowercase();
      let self_lower   = self.content.to_lowercase();
      let stripped     = self_lower.strip_prefix(&prefix_lower)?;
      let new_len      = stripped.len();
      let delta        = old_len - new_len;
      Some(self.content[delta..].to_string())
    } else {
      self.content.strip_prefix(prefix).map(ToString::to_string)
    }
  }
}

pub(crate) fn complete_signals(start: &str) -> Vec<Candidate> {
  let map_closure = if start.starts_with("SIG") || start.is_empty() {
    |s: Signal| s.to_string()
  } else {
    |s: Signal| {
      s.to_string()
        .strip_prefix("SIG")
        .unwrap_or(s.as_ref())
        .to_string()
    }
  };
  Signal::iterator()
    .map(map_closure)
    .map(Candidate::from)
    .filter(|s| s.is_match(start))
    .collect()
}

pub(crate) fn complete_aliases(start: &str) -> Vec<Candidate> {
  Shed::logic(|l| {
    l.aliases()
      .iter()
      .map(|(a, v)| Candidate::from(a.clone()).with_desc(&v.body()))
      .filter(|a| a.is_match(start))
      .collect()
  })
}

pub(crate) fn complete_jobs(start: &str) -> Vec<Candidate> {
  if let Some(prefix) = start.strip_prefix('%') {
    Shed::jobs(|j| {
      j.jobs()
        .iter()
        .filter_map(|j| j.as_ref())
        .filter_map(|j| {
          let name     = j.name()?;
          let pgid     = j.pgid();
          let cmd_line = j.get_cmd_line();
          Some(Candidate::from(name.to_string()).with_desc(&varstr!("{pgid} ({cmd_line})")))
        })
        .filter(|name| name.is_match(prefix))
        .map(|name| format!("%{name}").into())
        .collect()
    })
  } else {
    Shed::jobs(|j| {
      j.jobs()
        .iter()
        .filter_map(|j| j.as_ref())
        .map(|j| Candidate::from(j.pgid().to_string()).with_desc(&j.get_cmd_line()))
        .filter(|pgid| pgid.is_match(start))
        .collect()
    })
  }
}

pub(crate) fn complete_users(start: &str) -> Vec<Candidate> {
  let Ok(passwd) = std::fs::read_to_string("/etc/passwd") else {
    return vec![];
  };
  passwd
    .lines()
    .filter_map(|line| line.split(':').next())
    .map(Candidate::from)
    .filter(|username| username.is_match(start))
    .collect()
}

pub(crate) fn complete_vars(start: &str) -> Vec<Candidate> {
  Shed::vars(|v| {
    v.flatten_vars()
      .keys()
      .map(|s| {
        if let Some(val) = try_var!(s) {
          let desc: ShStr = val
            .to_str_lossy()
            .escape_debug()
            .collect::<String>()
            .as_bytes()
            .into();
          Candidate::from(s).with_desc(&desc)
        } else {
          Candidate::from(s)
        }
      })
      .filter(|c| c.is_match(start) && c.content() != start)
      .collect::<Vec<_>>()
  })
}

pub(crate) fn complete_vars_raw(raw: &str) -> Vec<Candidate> {
  Shed::vars(|v| {
    v.flatten_vars()
      .keys()
      .map(|k| {
        if let Some(val) = try_var!(k) {
          Candidate::from(k.clone()).with_desc(&val)
        } else {
          Candidate::from(k.clone())
        }
      })
      .filter(|c| c.is_match(raw) && c.content() != raw)
      .collect::<Vec<_>>()
  })
}

fn complete_builtins(start: &str) -> Vec<Candidate> {
  BUILTIN_NAMES
    .iter()
    .map(|n| Candidate::from(n.to_str_lossy()))
    .filter(|b| b.is_match(start))
    .collect()
}

fn complete_ex_commands(start: &str) -> Vec<Candidate> {
  super::editmode::COMMANDS
    .iter()
    .map(|(c, _)| Candidate::from(*c))
    .filter(|c| c.is_match(start))
    .collect()
}

fn command_utils() -> Vec<Utility> {
  let mut utils = Vec::new();
  Shed::logic(|l| {
    utils.extend(l.aliases().keys().cloned().map(Utility::alias));
    utils.extend(l.funcs().keys().cloned().map(Utility::function));
  });
  utils.extend(BUILTIN_NAMES.iter().map(|n| Utility::builtin((*n).into())));
  Shed::cache(|c| {
    utils.extend(
      c.path_cache()
        .entries()
        .map(|(name, path)| Utility::command(name.clone(), path.clone())),
    );
  });
  utils.extend(
    MetaTab::get_exec_files_in_cwd()
      .into_iter()
      .map(|rc| (*rc).clone()),
  );
  utils
}

fn complete_commands(start: &str, cursor_pos: usize) -> Vec<Candidate> {
  if strops::has_unescaped(start.as_bytes(), b"/") {
    return complete_path(start, cursor_pos)
      .into_iter()
      .filter(|c| {
        // lets just check the description
        // so we can avoid making another metadata syscall
        let desc = c.desc.as_deref().unwrap_or("");
        desc.starts_with("dir") || desc.starts_with("exec")
      })
      .collect();
  }

  let mut candidates: Vec<Candidate> = command_utils()
    .into_iter()
    .map(Candidate::from)
    .filter(|c| c.is_match(start))
    .collect();

  if shopt!(core.autocd) {
    let dirs = complete_dirs(start, cursor_pos);
    candidates.extend(dirs);
  }

  candidates.sort();
  candidates
}

fn complete_dirs(start: &str, cursor_pos: usize) -> Vec<Candidate> {
  let filenames = complete_path(start, cursor_pos);

  filenames
    .into_iter()
    .filter(|f| std::fs::metadata(&f.content).is_ok_and(|m| m.is_dir()))
    .collect()
}

fn unescape_for_completion(raw: &str) -> String {
  let unescaped = escape::unescape_str(raw.as_bytes());
  var::expand_raw_inner(None, &mut unescaped.cursor(), false, false).map_or_else(
    |_| raw.to_string(),
    |s| String::from_utf8_lossy(s.as_bytes()).into_owned(),
  )
}

/// Length of the longest byte-aligned common suffix between `a` and `b`.
fn common_suffix_len(a: &str, b: &str) -> usize {
  let     a   = a.as_bytes();
  let     b   = b.as_bytes();
  let     max = a.len().min(b.len());
  let mut n   = 0;
  while n < max && a[a.len() - 1 - n] == b[b.len() - 1 - n] {
    n += 1;
  }
  // back off if the split lands mid-codepoint
  let mut adjusted = a.len() - n;
  while adjusted < a.len() && !is_char_boundary(a, adjusted) {
    adjusted += 1;
  }
  a.len() - adjusted
}

fn is_char_boundary(bytes: &[u8], i: usize) -> bool {
  i == 0 || i == bytes.len() || (bytes[i] as i8) >= -0x40
}

/// Reconstruct a candidate's display form: keep the user's literal input
/// (preserving `~`, `$VAR`, shell escapes) and escape only the filesystem-
/// derived suffix. Tries an exact `strip_prefix(expanded)` first for the
/// common no-expansion / escape-bearing case; falls back to a common-suffix
/// splice for `~`/`$VAR` structural prefixes and case-insensitive matches.
fn splice_literal_prefix(literal: &str, expanded: &str, candidate: &str) -> ShStr {
  if let Some(rest) = candidate.strip_prefix(expanded) {
    let rest_escaped = escape::escape_str(rest);
    return varstr!("{literal}{rest_escaped}");
  }

  let suffix_len          = common_suffix_len(literal, expanded);
  let literal_structural  = &literal[..literal.len() - suffix_len];
  let expanded_structural = &expanded[..expanded.len() - suffix_len];

  match candidate.strip_prefix(expanded_structural) {
    Some(rest) => {
      let rest_escaped = escape::escape_str(rest);
      varstr!("{literal_structural}{rest_escaped}")
    }
    None => escape::escape_str(candidate).into(),
  }
}

/// Map a cursor offset in `literal` onto the matching offset in `expanded`.
///
/// `unescape_for_completion` removes escapes and expands `$VAR`/`~`, so the two
/// strings do not share an index space; expanding the literal text before the
/// cursor gives the offset its prefix occupies once expanded. Returns the end of
/// `expanded` when in-word completion is off or the cursor is already there, so
/// the pattern stays anchored at the end as a plain prefix match.
fn expanded_cursor(literal: &str, expanded: &str, cursor: usize) -> usize {
  if !shopt!(prompt.completion_in_word) || cursor >= literal.len() {
    return expanded.len();
  }
  let Some(before) = literal.get(..cursor) else {
    return expanded.len();
  };
  unescape_for_completion(before).len().min(expanded.len())
}

/// Run a path-shaped completion against the expanded form of `literal`,
/// then splice the literal back over each candidate so `$VAR`/`~` survive.
///
/// `cursor` is a byte offset into `literal`; pass `literal.len()` for callers
/// that already hold only the text before the cursor.
fn with_expanded_prefix<F>(literal: &str, cursor: usize, comp_func: F) -> Vec<Candidate>
where
  F: FnOnce(&str, usize) -> Vec<Candidate>,
{
  let expanded   = unescape_for_completion(literal);
  let split      = expanded_cursor(literal, &expanded, cursor);
  let candidates = comp_func(&expanded, split);
  candidates
    .into_iter()
    .map(|mut c| {
      c.content = splice_literal_prefix(literal, &expanded, &c.content)
        .to_str_lossy()
        .into_owned();
      c
    })
    .collect()
}

/// Complete one alternative of a brace group against the filesystem.
///
/// The segment is swapped for a marker so the rest of the word, including any
/// other brace groups, can be expanded normally; every expansion still holding
/// the marker is one of ours and yields a concrete prefix and suffix. Globbing
/// `prefix + segment* + suffix` and stripping those two back off recovers the
/// text for this segment alone.
///
/// `item` is a range into `word`; `cursor` is absolute within `word`.
fn complete_brace_item(
  word: &str,
  item: &Range<usize>,
  group: &Range<usize>,
  cursor: usize,
  slots: usize,
  siblings: &[String],
) -> BraceCompletion {
  let hole = markers::COMPLETION_HOLE.to_string();
  let Some((head, tail)) = word.get(..group.start).zip(word.get(group.end..)) else {
    return BraceCompletion::none(item.end);
  };
  let Some(segment) = word.get(item.clone()) else {
    return BraceCompletion::none(item.end);
  };

  // Nothing after the group means nothing anchors the end of the match, so a
  // boundary has to be derived and the factored tail written out past the
  // closer. That makes the group's own closer and any later alternatives part
  // of what gets replaced; otherwise only this alternative is touched.
  let factored    = tail.is_empty();
  let replace_end = if factored { group.end } else { item.end };
  let between = if factored {
    word
      .get(item.end..group.end)
      .map_or("", |mid| mid.strip_suffix('}').unwrap_or(mid))
  } else {
    ""
  };

  let at = cursor.saturating_sub(item.start).min(segment.len());
  let (seg_pre, seg_post) = if shopt!(prompt.completion_in_word) && word.is_char_boundary(cursor) {
    segment.split_at(at)
  } else {
    (segment, "")
  };

  // Only the alternative itself is replaced, so the text around the group stays
  // in the buffer verbatim and is expanded here purely to match against. That
  // makes this simpler than `with_expanded_prefix`, which has to splice the
  // literal form back over its candidates. Each half of the alternative is
  // unescaped after the split, so no literal-to-expanded index mapping is
  // needed either.
  let seg_pre   = unescape_for_completion(seg_pre);
  let seg_post  = unescape_for_completion(seg_post);

  let first_alt = slots <= 1;

  // Stand the marker in for the entire group, closer and all. The group's own
  // alternatives are irrelevant to the text around it, and replacing the whole
  // thing keeps the braces balanced wherever the item sits; first, last or
  // in the middle, nested or not. Any *other* group in the word still expands,
  // which is what gives each branch its own concrete prefix and suffix.
  let probe     = format!("{head}{hole}{tail}");

  let expanded_siblings = siblings
    .iter()
    .map(|sib| unescape_for_completion(sib))
    .collect::<Vec<String>>();
  let match_siblings: HashSet<&str> = expanded_siblings.iter().map(String::as_str).collect();
  let siblings      : HashSet<&str> = siblings.iter().map(String::as_str).collect();
  let opts = GlobOpts::new()
    .no_case(shopt!(prompt.completion_ignore_case))
    .null_glob(true);

  let mut seen = HashSet::default();
  let mut out  = vec![];

  for shape in brace::expand_braces_full(None, probe.as_bytes()) {
    let shape = shape.to_str_lossy();
    let Some((pre, post)) = shape.split_once(hole.as_str()) else {
      continue;
    };
    let pre         = unescape_for_completion(pre);
    let post        = unescape_for_completion(post);
    let (pre, post) = (pre.as_str(), post.as_str());

    let suffixes = if !factored {
      HashSet::default()
    } else if first_alt {
      HashSet::from_iter([pool_suffix(pre, opts)])
    } else {
      group_suffixes(pre, &match_siblings, opts)
    };

    let pat = format!("{pre}{seg_pre}*{seg_post}{post}");

    for hit in glob::expand_glob_with(pat.as_bytes(), opts) {
      let hit = String::from_utf8_lossy(&hit).into_owned();
      let Some(body) = hit.strip_prefix(pre).and_then(|m| m.strip_suffix(post)) else {
        continue;
      };

      let (found, trailing) = split_group_suffix(body, &seg_pre, &suffixes);

      // Offering an alternative the group already lists is never useful.
      if siblings.contains(found) {
        continue;
      }

      // The first alternative gets a comma, to continue the group
      let comma = if first_alt { "," } else { "" };
      let content = if factored {
        format!("{found}{comma}{between}}}{trailing}")
      } else {
        format!("{found}{comma}")
      };
      if !seen.insert(content.clone()) {
        continue;
      }

      // Park the cursor just past this alternative's own text, inside the
      // group, so another one can be typed without moving back in. For the
      // first alternative that is past the comma just added; otherwise it is
      // directly after the completed text, and the user types their own comma
      // -- adding one here would leave an empty alternative behind if they
      // stopped, which would expand to a path that does not exist.
      let caret = found.len() + usize::from(first_alt);
      out.push(Candidate::from(content.as_str()).with_cursor(caret));
    }
  }

  BraceCompletion {
    candidates: out,
    replace_end,
  }
}

/// A brace-segment completion, plus how much of the word its candidates stand
/// in for: just this alternative, or through the end of the group when a tail
/// had to be factored out past the closer.
struct BraceCompletion {
  candidates : Vec<Candidate>,
  replace_end: usize,
}

impl BraceCompletion {
  fn none(replace_end: usize) -> Self {
    Self {
      candidates: vec![],
      replace_end,
    }
  }
}

/// Longest suffix shared by every plausible alternative under `head`.
fn pool_suffix(head: &str, opts: GlobOpts) -> String {
  let hits = glob::expand_glob_with(format!("{head}*").as_bytes(), opts);
  let pool = hits
    .iter()
    .filter_map(|hit| {
      String::from_utf8_lossy(hit)
        .get(head.len()..)
        .filter(|rest| !rest.is_empty())
        .map(str::to_string)
    })
    .collect::<Vec<String>>();

  let Some(first) = pool.first() else {
    return String::new();
  };

  let mut shared = 0;
  while pool.iter().all(|entry| {
    entry.len() > shared
      && entry.as_bytes()[entry.len() - 1 - shared] == first.as_bytes()[first.len() - 1 - shared]
  }) {
    shared += 1;
  }

  first[first.len() - shared..].to_string()
}

/// Suffixes that keep every alternative already in the group resolving.
fn group_suffixes(head: &str, siblings: &HashSet<&str>, opts: GlobOpts) -> HashSet<String> {
  let mut common: Option<HashSet<String>> = None;

  for sib in siblings {
    let cut  = head.len() + sib.len();
    let hits = glob::expand_glob_with(format!("{head}{sib}*").as_bytes(), opts);
    let set = hits
      .iter()
      .filter_map(|hit| {
        String::from_utf8_lossy(hit)
          .get(cut..)
          .filter(|rest| !rest.is_empty())
          .map(str::to_string)
      })
      .collect::<HashSet<String>>();

    if set.is_empty() {
      continue;
    }
    common = Some(match common {
      Some(prev) => prev.intersection(&set).cloned().collect(),
      None       => set,
    });
  }

  common.unwrap_or_default()
}

/// Split a match's text into the part that becomes this segment and the part
/// that belongs after the group, using the longest shared suffix that leaves a
/// segment still beginning with what the user typed.
///
/// With no usable suffix the whole thing is the segment, which is all an
/// unconstrained group can offer.
fn split_group_suffix<'b>(
  body: &'b str,
  typed: &str,
  suffixes: &HashSet<String>,
) -> (&'b str, &'b str) {
  let best = suffixes
    .iter()
    .filter(|suffix| {
      body.len() > suffix.len()
        && body.ends_with(suffix.as_str())
        && body[..body.len() - suffix.len()].starts_with(typed)
    })
    .max_by_key(|suffix| suffix.len());

  match best {
    Some(suffix) => body.split_at(body.len() - suffix.len()),
    None         => (body, ""),
  }
}

/// Glob filesystem paths starting with `path`. Expects `path` to be
/// pre-expanded; callers route through `with_expanded_prefix` for that.
/// Candidate content comes back unescaped; the wrapper escapes after
/// splicing.
fn complete_path(path: &str, cursor_pos: usize) -> Vec<Candidate> {
  let (prefix, postfix) = path.split_at_checked(cursor_pos).unwrap_or((path, ""));
  let prefix = if strops::ends_with_unescaped(prefix.as_bytes(), b"\\") {
    &prefix[..prefix.len() - 1]
  } else {
    prefix
  };

  let pat = format!("{prefix}*{postfix}");
  let opts = GlobOpts::new()
    .no_case(shopt!(prompt.completion_ignore_case))
    .null_glob(true);

  let candidates: Vec<Candidate> = glob::expand_glob_with(pat.as_bytes(), opts)
    .into_iter()
    .map(|it| paths::path_from_bytes(&it).to_path_buf().into())
    .collect();

  candidates
    .into_iter()
    .map(|mut c| {
      let is_dir = c.desc.as_ref().is_some_and(|d| d.contains("dir"));

      // glob strips a leading ./ even when the search pattern had it
      if path.starts_with("./") && !c.content.starts_with("./") && !c.content.starts_with('/') {
        c.content = format!("./{}", c.content);
      }
      if is_dir {
        c.content = format!("{}/", c.content);
      }
      c
    })
    .collect()
}

fn file_desc<P: AsRef<Path>>(path: P) -> ShStr {
  let path = path.as_ref();
  let Ok(meta) = path.metadata() else {
    return ShStr::default();
  };
  let kind = if meta.is_dir() {
    "dir"
  } else if path
    .symlink_metadata()
    .is_ok_and(|m| m.file_type().is_symlink())
  {
    "link"
  } else if meta.permissions().mode() & 0o111 != 0 {
    "exec"
  } else if meta.is_file() {
    "file"
  } else {
    "?"
  };

  let size = if kind == "dir" {
    String::from("-")
  } else {
    let mut buf = String::new();
    strops::format_size(meta.len(), &mut buf).ok();
    buf
  };
  let mode = strops::format_mode(meta.permissions().mode());

  varstr!("{kind:<4} {size:>6} {mode}")
}

pub(crate) enum CompSpecResult {
  NoSpec, // No compspec registered
  NoMatch {
    flags: CompOptFlags,
  }, /* Compspec found but no candidates matched, returns
           * behavior flags */
  Match {
    result: CompResult,
    flags : CompOptFlags,
  }, // Compspec found and candidates returned
}

#[derive(Default, Debug, Clone)]
pub(crate) struct BashCompSpec {
  /// -F: The name of a function to generate the possible completions.
  pub function: Option<ShStr>,
  /// -W: The list of words
  pub wordlist: Option<Vec<ShStr>>,

  pub targets: CompFlags,

  pub flags : CompOptFlags,
  /// The original command
  pub source: ShStr,
}

#[allow(dead_code)]
impl BashCompSpec {
  pub(crate) fn new() -> Self {
    Self::default()
  }
  pub(crate) fn with_func(mut self, func: ShStr) -> Self {
    self.function = Some(func);
    self
  }
  pub(crate) fn with_wordlist(mut self, wordlist: Vec<ShStr>) -> Self {
    self.wordlist = Some(wordlist);
    self
  }
  pub(crate) fn with_source(mut self, source: ShStr) -> Self {
    self.source = source;
    self
  }
  fn toggle_flag(self, flag: CompFlags, enable: bool) -> Self {
    let Self { targets, .. } = self;
    let new_targets = if enable {
      targets | flag
    } else {
      targets & !flag
    };
    Self {
      targets: new_targets,
      ..self
    }
  }
  pub(crate) fn files(self, enable: bool) -> Self {
    self.toggle_flag(CompFlags::FILES, enable)
  }
  pub(crate) fn dirs(self, enable: bool) -> Self {
    self.toggle_flag(CompFlags::DIRS, enable)
  }
  pub(crate) fn commands(self, enable: bool) -> Self {
    self.toggle_flag(CompFlags::CMDS, enable)
  }
  pub(crate) fn users(self, enable: bool) -> Self {
    self.toggle_flag(CompFlags::USERS, enable)
  }
  pub(crate) fn vars(self, enable: bool) -> Self {
    self.toggle_flag(CompFlags::VARS, enable)
  }
  pub(crate) fn signals(self, enable: bool) -> Self {
    self.toggle_flag(CompFlags::SIGNALS, enable)
  }
  pub(crate) fn jobs(self, enable: bool) -> Self {
    self.toggle_flag(CompFlags::JOBS, enable)
  }
  pub(crate) fn aliases(self, enable: bool) -> Self {
    self.toggle_flag(CompFlags::ALIAS, enable)
  }
  pub(crate) fn builtins(self, enable: bool) -> Self {
    self.toggle_flag(CompFlags::BUILTINS, enable)
  }
  pub(crate) fn from_comp_opts(opts: CompOpts) -> Self {
    let CompOpts {
      func,
      wordlist,
      action: _,
      flags,
      opt_flags,
    } = opts;
    Self {
      function: func,
      wordlist,
      targets: flags,
      flags: opt_flags,
      source: ShStr::default(),
    }
  }
  pub(crate) fn exec_comp_func(&self, ctx: &CompContext) -> ShResult<Vec<Candidate>> {
    let mut vars_to_unset = HashSet::default();
    for var in [
      "COMP_WORDS",
      "COMP_CWORD",
      "COMP_LINE",
      "COMP_POINT",
      "COMPREPLY",
    ] {
      vars_to_unset.insert(var.into());
    }
    let _guard = guards::var_ctx_guard(vars_to_unset);

    let CompContext {
      words,
      cword,
      line,
      cursor_pos,
    } = ctx;

    let raw_words = words.clone();
    Shed::vars_mut(|v| {
      v.set_var(
        b"COMP_WORDS",
        VarKind::arr(raw_words.into_iter().map(Into::into)),
        VarFlags::READONLY,
      )
    })?;
    Shed::vars_mut(|v| {
      v.set_var(
        b"COMP_CWORD",
        VarKind::string(cword.to_string().into()),
        VarFlags::READONLY,
      )
    })?;
    Shed::vars_mut(|v| {
      v.set_var(
        b"COMP_LINE",
        VarKind::string(line.into()),
        VarFlags::READONLY,
      )
    })?;
    Shed::vars_mut(|v| {
      v.set_var(
        b"COMP_POINT",
        VarKind::string(cursor_pos.to_string().into()),
        VarFlags::READONLY,
      )
    })?;

    let cmd_name  = words.first().cloned().unwrap_or_default();

    let cword_str = words.get(*cword).cloned().unwrap_or_default();

    let pword_str = if *cword > 0 {
      words.get(cword - 1).cloned().unwrap_or_default()
    } else {
      String::new()
    };

    let input = format!(
      "{} {} {} {}",
      self.function.as_ref().unwrap(),
      escape::shell_quote(cmd_name.as_bytes()),
      escape::shell_quote(cword_str.as_bytes()),
      escape::shell_quote(pword_str.as_bytes()),
    );

    let _cooked = Shed::term_mut(|t| t.yield_terminal(false));
    execute::exec_nonint(input.into(), Some("comp_function".into()))?;

    let comp_reply: Vec<Candidate> = Shed::vars(|v| v.get_arr_elems(b"COMPREPLY"))
      .into_iter()
      .map(Candidate::from)
      .collect();

    let comp_add: Vec<Candidate> = Shed::meta_mut(MetaTab::take_comp_candidates)
      .into_iter()
      .filter(|c| c.is_match(&cword_str))
      .collect();

    let candidates: Vec<Candidate> = comp_reply.into_iter().chain(comp_add).collect();

    Ok(candidates)
  }
}

impl CompSpec for BashCompSpec {
  fn complete(&self, ctx: &CompContext) -> ShResult<Vec<Candidate>> {
    let prefix    = &ctx.words[ctx.cword];

    let unescaped = escape::unescape_str(prefix.as_bytes());
    let expanded  = var::expand_raw_inner(None, &mut unescaped.cursor(), false, false)?;
    let stripped  = String::from_utf8_lossy(expanded.as_bytes()).into_owned();

    // path-shaped: wrapper handles expansion and escaping, candidates are
    // already display-ready and skip the reformat below
    let mut path_candidates: Vec<Candidate> = vec![];
    if self.targets.contains(CompFlags::FILES) {
      path_candidates.extend(with_expanded_prefix(prefix, prefix.len(), complete_path));
    }
    if self.targets.contains(CompFlags::DIRS) {
      path_candidates.extend(with_expanded_prefix(prefix, prefix.len(), complete_dirs));
    }
    if self.targets.contains(CompFlags::CMDS) {
      path_candidates.extend(with_expanded_prefix(
        prefix,
        prefix.len(),
        complete_commands,
      ));
    }

    // name-shaped: matched against the expanded form, then re-prefixed with
    // the user's literal text below so escapes and markers survive
    let mut name_candidates: Vec<Candidate> = vec![];
    if self.targets.contains(CompFlags::VARS) {
      name_candidates.extend(complete_vars_raw(&stripped));
    }
    if self.targets.contains(CompFlags::USERS) {
      name_candidates.extend(complete_users(&stripped));
    }
    if self.targets.contains(CompFlags::JOBS) {
      name_candidates.extend(complete_jobs(&stripped));
    }
    if self.targets.contains(CompFlags::ALIAS) {
      name_candidates.extend(complete_aliases(&stripped));
    }
    if self.targets.contains(CompFlags::SIGNALS) {
      name_candidates.extend(complete_signals(&stripped));
    }
    if self.targets.contains(CompFlags::BUILTINS) {
      name_candidates.extend(complete_builtins(&stripped));
    }
    if let Some(words) = &self.wordlist {
      name_candidates.extend(
        words
          .iter()
          .map(Candidate::from)
          .filter(|w| w.is_match(&stripped)),
      );
    }
    if self.function.is_some() {
      name_candidates.extend(self.exec_comp_func(ctx)?);
    }

    let name_candidates: Vec<Candidate> = name_candidates
      .into_iter()
      .map(|mut c| {
        if let Some(tail) = c.strip_prefix(&stripped) {
          let ignore_case = shopt!(prompt.completion_ignore_case);
          let new_prefix = if ignore_case {
            let match_len  = c.content.len() - tail.len();
            let cand_match = &c.content[..match_len];
            let struct_len = prefix.len().saturating_sub(stripped.len());

            let prefix     = &prefix[..struct_len];
            format!("{prefix}{cand_match}")
          } else {
            prefix.clone()
          };

          let tail = if self.flags.contains(CompOptFlags::FILENAMES) {
            // TODO: make sure this stat call doesn't destroy performance
            // for long candidate lists
            if std::fs::metadata(&tail).is_ok_and(|m| m.is_dir()) {
              escape::escape_str(&format!("{tail}/"))
            } else {
              escape::escape_str(&tail)
            }
          } else {
            tail
          };

          c.content = format!("{new_prefix}{tail}");
        }
        c
      })
      .collect();

    let mut candidates: Vec<Candidate> =
      path_candidates.into_iter().chain(name_candidates).collect();

    candidates.sort(); // ascending alphabetical (Candidate::cmp compares content)

    Ok(candidates)
  }

  fn source(&self) -> &str {
    self.source.to_str().unwrap_or_default()
  }

  fn get_flags(&self) -> CompOptFlags {
    self.flags
  }
}

pub(crate) trait CompSpec: Debug + CloneCompSpec {
  fn complete(&self, ctx: &CompContext) -> ShResult<Vec<Candidate>>;
  fn source(&self) -> &str;
  fn get_flags(&self) -> CompOptFlags {
    CompOptFlags::empty()
  }
}

pub(crate) trait CloneCompSpec {
  fn clone_box(&self) -> Box<dyn CompSpec>;
}

impl<T: CompSpec + Clone + 'static> CloneCompSpec for T {
  fn clone_box(&self) -> Box<dyn CompSpec> {
    Box::new(self.clone())
  }
}

impl Clone for Box<dyn CompSpec> {
  fn clone(&self) -> Self {
    self.clone_box()
  }
}

#[derive(Debug, Clone)]
pub(crate) struct CompContext {
  pub words     : Vec<String>,
  pub cword     : usize,
  pub line      : String,
  pub cursor_pos: usize,
}

impl CompContext {
  pub(crate) fn cmd(&self) -> Option<&str> {
    self.words.first().map(String::as_str)
  }
}

pub(crate) enum CompResult {
  NoMatch,
  Exact { result: Candidate },
  CommonPrefix { result: Candidate },
  Many { candidates: Vec<Candidate> },
}

impl CompResult {
  pub(super) fn from_candidates(mut candidates: Vec<Candidate>) -> Self {
    if candidates.is_empty() {
      Self::NoMatch
    } else if candidates.len() == 1 {
      Self::Exact {
        result: candidates.remove(0),
      }
    } else {
      Self::Many { candidates }
    }
  }

  pub(super) fn try_collapse_by_prefix(self, typed: &str) -> Self {
    let Self::Many { candidates } = self else {
      return self;
    };
    let min_end = typed.len();

    let Some(first) = candidates.first() else {
      return Self::Many { candidates };
    };
    let     f_content = first.content();
    let mut end       = first.len();

    for cand in &candidates[1..] {
      let c = cand.content();
      let common_bytes = first
        .char_indices()
        .zip(c.char_indices())
        .take_while(|((_, c1), (_, c2))| c1 == c2)
        .last()
        .map_or(0, |((i, ch), _)| i + ch.len_utf8());
      end = end.min(common_bytes);

      if end == 0 {
        return Self::Many { candidates }; // no common prefix, can't collapse
      }
    }

    if end > min_end {
      Self::CommonPrefix {
        result: f_content[..end].into(),
      }
    } else {
      Self::Many { candidates }
    }
  }
}

/// The shape of a completion result as returned across the `Completer` trait
/// boundary. Carries the spliced line plus the kind of match it represents.
///
/// `Exact` and `CommonPrefix` mirror their `CompResult` counterparts; `Cycled`
/// covers the case where the user pressed Tab on an already-active completer
/// to cycle through the candidate list.
#[derive(Debug, Clone)]
pub(crate) enum CompMatch {
  Exact { line: String },
  CommonPrefix { line: String },
  Cycled { line: String },
}

impl CompMatch {
  pub(crate) fn into_line(self) -> String {
    match self {
      Self::Exact { line } | Self::CommonPrefix { line } | Self::Cycled { line } => line,
    }
  }
  /// Reuse the variant of `self` but swap in a different spliced line. Useful
  /// for outer completers that wrap `SimpleCompleter`: they want to preserve
  /// the match-kind their inner completer determined, but the line they emit
  /// is built from their own splicing logic.
  pub(crate) fn with_line(self, line: String) -> Self {
    match self {
      Self::Exact { .. }        => Self::Exact { line },
      Self::CommonPrefix { .. } => Self::CommonPrefix { line },
      Self::Cycled { .. }       => Self::Cycled { line },
    }
  }
}

pub(crate) enum CompResponse {
  Accept(Candidate),  // user accepted completion
  Preview(Candidate), // splice candidate into the buffer but keep completer active (Tab-cycle preview)
  Consumed,           // key was handled, but completion remains active
  Passthrough,        // key falls through
  Dismiss,            // user canceled completion
  DismissPassthrough, // dismisses completer, and passes input to the main editor
}

#[derive(Debug, Clone, Copy)]
pub(crate) enum CompSource {
  Shell,
  ExMode,
}

pub(crate) trait Completer {
  fn complete(
    &mut self,
    line: String,
    cursor_pos: usize,
    direction: i32,
    source: CompSource,
  ) -> ShResult<Option<CompMatch>>;
  fn reset(&mut self);
  fn reset_stay_active(&mut self);
  fn is_active(&self) -> bool;
  fn all_candidates(&self) -> Vec<Candidate> {
    vec![]
  }
  fn predicted_rows(&self) -> Option<usize> {
    None
  }
  /// Column of the cursor within the overlay's query line, if it has one.
  fn query_cursor_col(&self) -> Option<usize> {
    None
  }
  fn selected_candidate(&self) -> Option<Candidate>;
  fn token_span(&self) -> (usize, usize);
  fn original_input(&self) -> &str;
  fn token(&self) -> &str {
    let orig   = self.original_input();
    let (s, e) = self.token_span();
    orig.get(s..e).unwrap_or(orig)
  }
  fn draw(&mut self) -> usize;
  fn clear(&mut self) {}
  fn set_prompt_line_context(&mut self, _line_width: usize, _cursor_col: usize) {}
  fn handle_key(&mut self, key: K) -> ShResult<CompResponse>;
  fn get_completed_line(&self, candidate: &str) -> String;
}

#[derive(Default, Debug, Clone)]
pub(crate) struct SimpleCompleter {
  pub candidates    : Vec<Candidate>,
  pub selected_idx  : usize,
  pub original_input: String,
  pub token_span    : (usize, usize),
  pub cursor_pos    : usize,
  pub active        : bool,
  pub dirs_only     : bool,
  pub add_space     : bool,
}

impl Completer for SimpleCompleter {
  fn all_candidates(&self) -> Vec<Candidate> {
    self.candidates.clone()
  }
  fn reset_stay_active(&mut self) {
    let active = self.is_active();
    self.reset();
    self.active = active;
  }
  fn get_completed_line(&self, _candidate: &str) -> String {
    self.get_completed_line()
  }
  fn complete(
    &mut self,
    line: String,
    cursor_pos: usize,
    direction: i32,
    source: CompSource,
  ) -> ShResult<Option<CompMatch>> {
    if self.active {
      Ok(Some(CompMatch::Cycled {
        line: self.cycle_completion(direction),
      }))
    } else {
      self.start_completion(line, cursor_pos, source)
    }
  }

  fn reset(&mut self) {
    *self = Self::default();
  }

  fn is_active(&self) -> bool {
    self.active
  }

  fn selected_candidate(&self) -> Option<Candidate> {
    self.candidates.get(self.selected_idx).cloned()
  }

  fn token_span(&self) -> (usize, usize) {
    self.token_span
  }

  fn draw(&mut self) -> usize {
    0
  }

  fn original_input(&self) -> &str {
    &self.original_input
  }

  fn handle_key(&mut self, _key: K) -> ShResult<CompResponse> {
    Ok(CompResponse::Passthrough)
  }
}

impl SimpleCompleter {
  pub(super) fn cycle_completion(&mut self, direction: i32) -> String {
    if self.candidates.is_empty() {
      return self.original_input.clone();
    }

    let len = self.candidates.len();
    self.selected_idx = (self.selected_idx as i32 + direction).rem_euclid(len as i32) as usize;

    self.get_completed_line()
  }

  pub(super) fn add_spaces(&mut self) {
    if self.add_space {
      self.candidates = std::mem::take(&mut self.candidates)
        .into_iter()
        .map(|c| {
          if !strops::ends_with_unescaped(c.as_bytes(), b"/") 		// directory
					&& !strops::ends_with_unescaped(c.as_bytes(), b"=") 		// '='-type arg
					&& !strops::ends_with_unescaped(c.as_bytes(), b" ")
          {
            // already has a space
            Candidate::from(format!("{c} "))
          } else {
            c
          }
        })
        .collect();
    }
  }

  pub(super) fn start_completion(
    &mut self,
    line: String,
    cursor_pos: usize,
    source: CompSource,
  ) -> ShResult<Option<CompMatch>> {
    let result = self.get_candidates(&line, cursor_pos, source)?;
    self.cursor_pos = cursor_pos;
    match result {
      CompResult::Many { candidates } => {
        self.candidates = candidates;
        self.add_spaces();
        self.selected_idx = 0;
        self.original_input = line;
        self.active = true;

        Ok(Some(CompMatch::Cycled {
          line: self.get_completed_line(),
        }))
      }
      CompResult::Exact { result } => {
        self.candidates = vec![result];
        self.add_spaces();
        self.selected_idx = 0;
        self.original_input = line;
        self.active = false;

        Ok(Some(CompMatch::Exact {
          line: self.get_completed_line(),
        }))
      }
      CompResult::CommonPrefix { result } => {
        self.candidates = vec![result];
        self.selected_idx = 0;
        self.original_input = line;
        self.active = false;

        Ok(Some(CompMatch::CommonPrefix {
          line: self.get_completed_line(),
        }))
      }
      CompResult::NoMatch => Ok(None),
    }
  }

  pub(super) fn get_completed_line(&self) -> String {
    if self.candidates.is_empty() {
      return self.original_input.clone();
    }
    let selected     = &self.candidates[self.selected_idx];
    let (start, end) = self.token_span;
    format!(
      "{}{}{}",
      &self.original_input[..start],
      selected.as_str(),
      &self.original_input[end..],
    )
  }

  pub(super) fn build_comp_ctx(tks: &[CtxTk], line: &str, cursor_pos: usize) -> CompContext {
    let mut ctx = CompContext {
      words: vec![],
      cword: 0,
      line: line.to_string(),
      cursor_pos,
    };

    let segments = tks
      .split(|t| matches!(t.class(), CtxTkRule::Operator | CtxTkRule::Separator))
      .filter(|&s| !s.is_empty())
      .map(<[CtxTk]>::to_vec)
      .collect::<Vec<_>>();

    if segments.is_empty() {
      return ctx;
    }

    let relevant_pos = segments
      .iter()
      .position(|tks| {
        tks
          .iter()
          .next()
          .is_some_and(|tk| tk.range().start > cursor_pos)
      })
      .map_or(segments.len().saturating_sub(1), |i| i.saturating_sub(1));

    // filter out ex tokens, makes completion after '!'
    // in ex mode work automatically
    let relevant: Vec<CtxTk> = segments[relevant_pos]
      .iter()
      .filter(|tk| !tk.class().is_ex_tk())
      .cloned()
      .collect();

    let mut words = relevant
      .iter()
      .map(|s| s.slice().to_string())
      .collect::<Vec<_>>();

    let cword = if let Some(pos) = relevant
      .iter()
      .position(|tk| tk.range_inclusive().contains(&cursor_pos))
    {
      pos
    } else {
      let insert_pos = relevant
        .iter()
        .position(|tk| tk.range().start > cursor_pos)
        .unwrap_or(relevant.len());
      words.insert(insert_pos, String::new());
      insert_pos
    };

    ctx.words = words;
    ctx.cword = cword;

    ctx
  }

  fn run_comp_spec(ctx: &CompContext, spec: &dyn CompSpec) -> ShResult<CompSpecResult> {
    let candidates = spec.complete(ctx)?;
    if candidates.is_empty() {
      Ok(CompSpecResult::NoMatch {
        flags: spec.get_flags(),
      })
    } else {
      Ok(CompSpecResult::Match {
        result: CompResult::from_candidates(candidates),
        flags : spec.get_flags(),
      })
    }
  }

  pub(super) fn try_comp_spec(ctx: &CompContext) -> ShResult<CompSpecResult> {
    let Some(cmd) = ctx.cmd() else {
      return Ok(CompSpecResult::NoSpec);
    };

    if let Some(spec) = Shed::meta(|m| m.get_comp_spec(cmd)) {
      return Self::run_comp_spec(ctx, &*spec);
    }

    if let Some(src) = Shed::logic_mut(|l| l.take_comp_autoload(cmd.as_bytes())) {
      src.source()?;
      if let Some(spec) = Shed::meta(|m| m.get_comp_spec(cmd)) {
        return Self::run_comp_spec(ctx, &*spec);
      }
    }

    Ok(CompSpecResult::NoSpec)
  }

  pub(super) fn get_candidates(
    &mut self,
    line: &str,
    cursor_pos: usize,
    source: CompSource,
  ) -> ShResult<CompResult> {
    let tks = match source {
      CompSource::Shell  => context::get_context_tokens(line),
      CompSource::ExMode => context::get_ex_context_tokens(line),
    };
    let (strat, replace_span, leaf_cursor_pos) = CompStrat::resolve(&tks, cursor_pos);

    self.token_span = (replace_span.start, replace_span.end);

    // reset this inbetween completions
    self.add_space = false;
    let mut result = match strat {
      CompStrat::Var { prefix }       => CompResult::from_candidates(complete_vars(&prefix)),
      CompStrat::Tilde { prefix }     => CompResult::from_candidates(complete_users(&prefix)),
      CompStrat::ExCommand { prefix } => CompResult::from_candidates(complete_ex_commands(&prefix)),
      CompStrat::Builtin { prefix }   => CompResult::from_candidates(complete_builtins(&prefix)),
      CompStrat::Command { prefix } => CompResult::from_candidates(with_expanded_prefix(
        &prefix,
        prefix.len(),
        complete_commands,
      )),
      CompStrat::Files { path } => {
        if self.dirs_only {
          CompResult::from_candidates(with_expanded_prefix(&path, leaf_cursor_pos, complete_dirs))
        } else {
          CompResult::from_candidates(with_expanded_prefix(&path, leaf_cursor_pos, complete_path))
        }
      }
      CompStrat::BraceItem {
        word,
        item,
        group,
        word_span,
        slots,
        siblings,
      } => {
        let done = complete_brace_item(&word, &item, &group, leaf_cursor_pos, slots, &siblings);
        let candidates = done.candidates;

        // `resolve` widens the span to the end of the group; narrow it back
        // when the candidates only stand in for this one alternative.
        self.token_span.1 = word_span.start + done.replace_end;

        if candidates.is_empty() {
          // Nothing matched as a brace group, so the braces are most likely
          // literal text (`foo{bar}baz` is a literal name in shell). Complete
          // the word as a path instead, which means widening the replacement
          // back out to the whole word.
          self.token_span = (word_span.start, word_span.end);
          CompResult::from_candidates(with_expanded_prefix(&word, leaf_cursor_pos, complete_path))
        } else {
          CompResult::from_candidates(candidates)
        }
      }
      CompStrat::Separator => CompResult::Exact {
        result: Candidate::from(";"),
      },
      CompStrat::Null => CompResult::NoMatch,
      CompStrat::Argument { path } => {
        let ctx = Self::build_comp_ctx(&tks, line, cursor_pos);
        match Self::try_comp_spec(&ctx)? {
          CompSpecResult::Match { result, flags } => {
            self.add_space = flags.contains(CompOptFlags::SPACE);
            result
          }
          CompSpecResult::NoSpec => {
            CompResult::from_candidates(with_expanded_prefix(&path, leaf_cursor_pos, complete_path))
          }
          CompSpecResult::NoMatch { flags } => {
            self.add_space = flags.contains(CompOptFlags::SPACE);
            if flags.contains(CompOptFlags::DIRNAMES) || self.dirs_only {
              CompResult::from_candidates(with_expanded_prefix(
                &path,
                leaf_cursor_pos,
                complete_dirs,
              ))
            } else if flags.contains(CompOptFlags::DEFAULT) {
              CompResult::from_candidates(with_expanded_prefix(
                &path,
                leaf_cursor_pos,
                complete_path,
              ))
            } else {
              CompResult::NoMatch
            }
          }
        }
      }
    };

    if let CompResult::Many { ref mut candidates } = result {
      candidates.sort_by(|a, b| {
        let a_content = a.content();
        let b_content = b.content();
        let a_len     = a_content.len();
        let b_len     = b_content.len();

        a_content.cmp(b_content).then_with(|| a_len.cmp(&b_len))
      });
      candidates.dedup();
    }

    // lastly, if all of the candidates contain a common prefix
    // then collapse them into a single candidate with just the prefix
    let typed = &line[self.token_span.0..self.token_span.1];
    Ok(result.try_collapse_by_prefix(typed))
  }
}
