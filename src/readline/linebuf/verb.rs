use super::{
  ShResult,
  editcmd::{Anchor, Bound, Cmd, Direction, EditCmd, Motion, To, Verb, Word},
  expand, motion,
  register::RegisterContent,
  status_msg,
};
use crate::{
  eval::lex::{LexFlags, LexStream, TkFlags, TkRule},
  expand::{Word as ExpWord, brace},
  state::vars::{ShStr, ShStrSliceExt},
  util, verb,
};

use super::{
  Grapheme, Line, Lines, MotionKind, Pos, SelectMode, killring, rot13_char, toggle_case_char,
};

impl super::LineBuf {
  #[expect(clippy::unit_arg)]
  pub(super) fn exec_verb(&mut self, cmd: &EditCmd) -> ShResult<()> {
    let EditCmd { verb, motion, .. } = cmd;

    let Some(Cmd(_, verb)) = verb else {
      // In visual mode a bare text object reshapes the whole selection to span
      // the object, rather than just moving the cursor to its far end the way
      // an ordinary motion would. Both the evaluation and the reshape happen
      // with the hint merged in, so a `vi"`/`va"` whose closing quote lives in
      // the hint resolves against real positions instead of an out-of-bounds
      // end that would get clamped after the hint is dropped.
      if self.is_selecting() && matches!(cmd.motion.as_ref(), Some(Cmd(_, Motion::TextObj(_)))) {
        return self.with_hint(|this| {
          if let Some(motion_kind) = this.eval_motion(cmd)? {
            this.select_text_object(&motion_kind);
          }
          Ok(())
        });
      }
      // For verb-less motions in insert mode, merge hint before evaluating
      // so motions like `w` can see into the hint text
      let result = self.eval_motion_with_hint(cmd)?;
      if let Some(motion_kind) = result {
        self.apply_motion_with_hint(&motion_kind)?;
      }
      return Ok(());
    };
    let count = motion.as_ref().map_or(1, |m| m.0);

    match verb {
      Verb::Delete |
      Verb::Change |
      Verb::Yank /*--------------------*/ => self.delete_change_yank(cmd),
      Verb::Kill /*====================*/ => self.kill(cmd),
      Verb::KillCycle /*---------------*/ => Ok(self.kill_cycle()),
      Verb::KillPut /*=================*/ => Ok(self.kill_put()),
      Verb::Rot13 /*-------------------*/ => self.rot13(cmd),
      Verb::ReplaceChar(ch) /*=========*/ => self.replace_char(cmd, *ch),
      Verb::ReplaceCharInplace(ch, count) => self.replace_char_inplace(cmd, *ch, *count),
      Verb::ReplaceOrInsertChar(ch) /*-*/ => self.replace_or_insert_char(cmd, *ch),
      Verb::ToggleCaseRange /*---------*/ => self.toggle_case_range(cmd),
      Verb::ToLower /*=================*/ => self.make_lower(cmd),
      Verb::ToUpper /*-----------------*/ => self.make_upper(cmd),
      Verb::Capitalize /*==============*/ => self.capitalize(cmd),
      Verb::Undo /*--------------------*/ => Ok(self.undo()),
      Verb::Redo /*====================*/ => Ok(self.redo()),
      Verb::Put(anchor) /*-------------*/ => self.put(cmd, *anchor),
      Verb::SwapVisualAnchor /*========*/ => Ok(self.swap_visual_anchor()),
      Verb::JoinLines /*---------------*/ => self.join_lines(cmd, count),
      Verb::InsertChar(ch) /*==========*/ => self.insert_char_verb(cmd, *ch),
      Verb::Indent /*==================*/ => self.indent(cmd),
      Verb::Dedent /*------------------*/ => self.dedent(cmd),
      Verb::Equalize /*================*/ => self.equalize_verb(cmd),
      Verb::PrintPosition /*-----------*/ => Ok(self.report_position()),
      Verb::TransposeChar /*===========*/ => Ok(self.transpose_char()),
      Verb::TransposeWord /*-----------*/ => Ok(self.transpose_word()),
      Verb::ExCmd(_) /*================*/ => self.dispatch_ex_node(cmd),
      Verb::ToggleCaseInplace(c) /*----*/ => Ok(self.toggle_case_inplace(*c)),
      Verb::InsertModeLineBreak(a) /*==*/ => Ok(self.break_line_verb(*a)),
      Verb::IncrementNumber(n) /*======*/ => Ok(self.adjust_number(i64::from(*n))),
      Verb::DecrementNumber(n) /*------*/ => Ok(self.adjust_number(-i64::from(*n))),
      Verb::Insert(s) /*---------------*/ => Ok(self.insert_str(&s.to_str_lossy())),
      Verb::AcceptLineOrNewline /*=====*/ => Ok(self.insert(Grapheme::from('\n'))),
      Verb::EndOfFile /*---------------*/ => Ok(self.lines.clear()),
      Verb::Expand /*==================*/ => self.expand(cmd, false),
      Verb::ExpandAll /*---------------*/ => self.expand(cmd, true),

      Verb::Complete
      | Verb::ExMode
      | Verb::InsertMode
      | Verb::SearchMode
      | Verb::RevSearchMode
      | Verb::NormalMode
      | Verb::VisualMode
      | Verb::VerbatimMode
      | Verb::ReplaceMode
      | Verb::VisualModeLine
      | Verb::VisualModeSelectLast => {
        let Some(motion_kind) = self.eval_motion_with_hint(cmd)? else {
          return Ok(());
        };
        self.apply_motion_with_hint(&motion_kind)
      }
      Verb::RepeatLast
      | Verb::RecordMacro
      | Verb::PlayMacro
      | Verb::Interrupt
      | Verb::HistoryDown
      | Verb::HistoryUp
      | Verb::DeleteOrEof
      | Verb::AcceptHint
      | Verb::ClearScreen => {
        log::warn!("{verb:?} should be handled in readline/mod.rs");
        Ok(())
      }
    }
  }
  fn inplace_mutation(&mut self, count: u16, f: impl Fn(&Grapheme) -> Grapheme) {
    let mut first = true;
    for _ in 0..count {
      if first {
        first = false;
      } else {
        self.cursor.pos = self.offset_cursor(0, 1);
      }
      let pos = self.cursor.pos;
      let motion = MotionKind::Char {
        start    : pos,
        end      : pos,
        inclusive: true,
      };
      self.motion_mutation(&motion, &f);
    }
  }
  fn expand(&mut self, cmd: &EditCmd, bang: bool) -> ShResult<()> {
    let EditCmd { register, .. } = cmd;
    let Some(motion) = self.eval_motion(cmd)? else {
      return Ok(());
    };
    let content     = self.yank_range(&motion);
    let reg_content = RegisterContent::from_extracted(content.clone(), &motion);

    let content_raw = content.join();

    // Brace expansion multiplies one word into several, so it has to be applied
    // per word: over a whole line it would duplicate every word that has no
    // braces in it (`echo foo{a,b}bar` becoming `echo fooabar echo foobbar`).
    // Without a brace anywhere the content is expanded in one piece, exactly as
    // before, so spacing inside it is preserved.
    let expanded = if content_raw.as_bytes().contains(&b'{') {
      let     handle = crate::state::register_source(&content_raw);
      let mut parts  = vec![];

      for tk in LexStream::new(&handle, LexFlags::empty()) {
        let tk = tk?;
        if matches!(tk.class, TkRule::Sep | TkRule::Comment) {
          continue;
        }
        if bang {
          // `expand_to_words` already brace expands, one word in to many out.
          parts.extend(tk.expand_to_words()?.iter().map(ExpWord::content));
          continue;
        }
        // There is no keep-quotes equivalent of `expand_to_words`, so the
        // alternatives are walked here instead.
        for alt in brace::expand_braces_full(None, &tk.slice()) {
          parts.push(
            expand::Expander::from_raw(alt.as_bytes(), TkFlags::empty()).expand_keep_quotes()?,
          );
        }
      }

      parts.join_with(" ")
    } else if bang {
      // got ':expand!'
      // perform full expansion on the content
      expand::Expander::from_raw(content_raw.as_bytes(), TkFlags::empty())
        .expand()?
        .join_with(" ")
    } else {
      // got ':expand'
      // perform partial expansion on the content
      // preserves quotes and stuff so command structure stays the same
      expand::Expander::from_raw(content_raw.as_bytes(), TkFlags::empty()).expand_keep_quotes()?
    };

    // if we are here, expanding did not produce an error
    // so we can replace the original text now

    self.delete_range(&motion);
    register.write_to_register(reg_content);

    self.fix_cursor();
    self.insert_str_verbatim(&expanded.to_str_lossy());

    Ok(())
  }
  fn delete_change_yank(&mut self, cmd: &EditCmd) -> ShResult<()> {
    let EditCmd {
      register,
      verb: Some(Cmd(_, verb)),
      ..
    } = cmd
    else {
      return Ok(());
    };
    let Some(motion) = self.eval_motion(cmd)? else {
      return Ok(());
    };
    let content = if *verb == Verb::Yank {
      self.yank_range(&motion)
    } else if *verb == Verb::Change && matches!(motion, MotionKind::Line { .. }) {
      let MotionKind::Line { start, end, .. } = &motion else {
        unreachable!()
      };
      let (insert_target, _) = util::ordered(*start, *end);
      let n_lines            = self.lines.len();
      let content            = self.delete_range(&motion);
      self.fix_cursor();
      if n_lines > 1 {
        // clamp insert target at new length
        let insert_at = insert_target.min(self.lines.len());
        self.lines.insert(insert_at, Line::default());
      }
      content
    } else {
      let lines = self.delete_range(&motion);
      self.fix_cursor();
      lines
    };
    let reg_content = RegisterContent::from_extracted(content.clone(), &motion);
    register.write_to_register(reg_content);

    match motion {
      MotionKind::Char { start, end, .. } => {
        let (s, _) = util::ordered(start, end);
        self.set_cursor(s);
      }
      MotionKind::Line {
        start,
        end,
        inclusive,
      } => {
        let end = if inclusive {
          end
        } else {
          end.saturating_sub(1)
        };
        let (s, _) = util::ordered(start, end);
        self.set_row(s);
        if *verb == Verb::Change {
          // we've gotta indent
          let     (start, _) = self.indent_levels_for_row(self.row());
          let     line       = self.cur_line_mut();
          let mut col        = 0;
          for tab in std::iter::repeat_n(Grapheme::from('\t'), start) {
            line.0.insert(col, tab);
            col += 1;
          }
          self.cursor.pos = self.offset_cursor(0, col as isize);
        }
      }
      MotionKind::Block { start, .. } => {
        let (s, _) = util::ordered(self.cursor.pos, start);
        self.set_cursor(s);
      }
    }

    Ok(())
  }
  fn kill(&mut self, cmd: &EditCmd) -> ShResult<()> {
    let Some(motion) = self.eval_motion(cmd)? else {
      return Ok(());
    };
    let mut content = self.delete_range(&motion);
    if self.kill_ring.merging
      && let Some(last) = self.kill_ring.kills.back_mut()
    {
      last.append(&mut content);
    } else {
      self.kill_ring.push_back(content);
      if self.kill_ring.len() > killring::MAX_KILL_RING {
        self.kill_ring.pop_front();
      }
    }

    self.kill_ring.merging = true;
    Ok(())
  }
  fn kill_cycle(&mut self) {
    let Some(content) = self.kill_ring.next() else {
      return;
    };
    let Some(span) = self.kill_ring.kill_cycle_span else {
      return;
    };
    let total_len: usize =
      content.iter().map(Line::len).sum::<usize>() + content.len().saturating_sub(1); // adds the newlines too

    let (s, e) = util::ordered(span.0, span.1);
    let _old   = self.extract_span((s, e), false);

    self.set_cursor(s);
    self.insert_lines_at(s, content);
    self.cursor.pos = self.offset_cursor_wrapping(0, total_len as isize);
    self.kill_ring.kill_cycle_span = Some((s, self.cursor.pos));
  }
  fn kill_put(&mut self) {
    let Some(content) = self.kill_ring.next() else {
      return;
    };
    let paste_pos = self.cursor.pos;
    let total_len: usize =
      content.iter().map(Line::len).sum::<usize>() + content.len().saturating_sub(1); // adds the newlines too
    self.insert_lines_at(paste_pos, content);
    self.cursor.pos = self.offset_cursor_wrapping(0, total_len as isize);
    self.kill_ring.kill_cycle_span = Some((paste_pos, self.cursor.pos));
  }
  fn capitalize(&mut self, cmd: &EditCmd) -> ShResult<()> {
    // Emacs Alt+C capitalization
    let Some(motion) = self.eval_motion(cmd)? else {
      return Ok(());
    };
    let mut capitalized = false;
    self.motion_mutation(&motion, |gr| {
      let Some(ch) = gr.as_char() else {
        return gr.clone();
      };
      if !ch.is_ascii_alphabetic() {
        return gr.clone();
      }

      if capitalized {
        gr.as_char()
          .map(|c| c.to_ascii_lowercase())
          .map_or_else(|| gr.clone(), Grapheme::from)
      } else {
        capitalized = true;
        gr.as_char()
          .map(|c| c.to_ascii_uppercase())
          .map_or_else(|| gr.clone(), Grapheme::from)
      }
    });
    self.apply_motion(&motion)?;
    self.cursor.pos = self.cursor.pos.col_add(1);
    Ok(())
  }
  fn replace_char(&mut self, cmd: &EditCmd, ch: char) -> ShResult<()> {
    let Some(motion) = self.eval_motion(cmd)? else {
      return Ok(());
    };
    self.motion_mutation(&motion, |_| Grapheme::from(ch));
    self.move_to_start(&motion);
    Ok(())
  }
  fn replace_char_inplace(&mut self, cmd: &EditCmd, ch: char, count: u16) -> ShResult<()> {
    self.inplace_mutation(count, |_| Grapheme::from(ch));
    if let Some(motion) = self.eval_motion_with_hint(cmd)? {
      self.apply_motion_with_hint(&motion)?;
    }
    Ok(())
  }
  /// Replace (`R`) mode key: overwrite the grapheme under the cursor, but when
  /// the cursor is at/past the end of the line (nothing to overwrite) insert
  /// instead, so `R` can extend the line. In both cases the trailing motion
  /// (`ForwardChar`) advances the cursor.
  fn replace_or_insert_char(&mut self, cmd: &EditCmd, ch: char) -> ShResult<()> {
    if self.col() < self.cur_line().len() {
      self.inplace_mutation(1, |_| Grapheme::from(ch));
    } else {
      self.insert(Grapheme::from(ch));
    }
    if let Some(motion) = self.eval_motion_with_hint(cmd)? {
      self.apply_motion_with_hint(&motion)?;
    }
    Ok(())
  }
  fn toggle_case_range(&mut self, cmd: &EditCmd) -> ShResult<()> {
    self.eval_map(cmd, toggle_case_char)
  }
  fn rot13(&mut self, cmd: &EditCmd) -> ShResult<()> {
    self.eval_map(cmd, rot13_char)
  }
  fn make_lower(&mut self, cmd: &EditCmd) -> ShResult<()> {
    self.eval_map(cmd, |c| c.to_ascii_lowercase())
  }
  fn make_upper(&mut self, cmd: &EditCmd) -> ShResult<()> {
    self.eval_map(cmd, |c| c.to_ascii_uppercase())
  }
  fn eval_map(&mut self, cmd: &EditCmd, map: fn(char) -> char) -> ShResult<()> {
    let Some(motion) = self.eval_motion(cmd)? else {
      return Ok(());
    };
    self.motion_mutation(&motion, |gr| {
      gr.as_char()
        .map(map)
        .map_or_else(|| gr.clone(), Grapheme::from)
    });
    self.move_to_start(&motion);
    Ok(())
  }
  fn toggle_case_inplace(&mut self, count: u16) {
    self.eval_map_inplace(count, toggle_case_char);
  }
  fn eval_map_inplace(&mut self, count: u16, map: fn(char) -> char) {
    self.inplace_mutation(count, |gr| {
      gr.as_char()
        .map(map)
        .map_or_else(|| gr.clone(), Grapheme::from)
    });
    self.cursor.pos = self.cursor.pos.col_add(1);
  }
  fn undo(&mut self) {
    self.edit_stack_op(true);
  }
  fn redo(&mut self) {
    self.edit_stack_op(false);
  }
  fn edit_stack_op(&mut self, is_undo: bool) {
    // Pop the next non-empty step from the source stack (borrow released before
    // we mutate `self.lines`).
    let edit = if is_undo {
      self.edit_stack.undo(&self.lines, self.cursor.pos)
    } else {
      self.edit_stack.redo(&self.lines, self.cursor.pos)
    };
    let Some(edit) = edit else { return };

    let cursor = if is_undo {
      edit.old_cursor()
    } else {
      edit.new_cursor()
    };

    if is_undo {
      edit.undo(&mut self.lines);
    } else {
      edit.redo(&mut self.lines);
    }
    self.cursor.pos = cursor;
  }
  fn put(&mut self, cmd: &EditCmd, anchor: Anchor) -> ShResult<()> {
    let EditCmd { register, .. } = cmd;
    let Some(content) = register.read_from_register() else {
      return Ok(());
    };
    let mut effective_anchor             = anchor;
    let mut selection_start: Option<Pos> = None;

    if let Some(motion) = self.select_range() {
      if let Motion::CharRange(s, e) = &motion {
        let (start, _) = util::ordered(*s, *e);
        selection_start = Some(start);
      }
      let rec_cmd = cmd
        .new_with_verb(Some(verb!(Verb::Delete)))
        .new_with_motion(Some(motion!(motion)));

      self.exec_verb(&rec_cmd)?;
      effective_anchor = Anchor::Before;
    }
    match content {
      RegisterContent::Span(lines) => {
        let move_cursor        = lines.len() == 1 && lines[0].len() > 1;
        let content_len: usize = lines.iter().map(Line::len).sum();
        let row                = selection_start.map_or_else(|| self.row(), |p| p.row);
        let col = if let Some(start) = selection_start {
          start.col.min(self.lines.get(row).map_or(0, Line::len))
        } else {
          match effective_anchor {
            Anchor::After  => (self.col() + 1).min(self.cur_line().len()),
            Anchor::Before => self.col(),
          }
        };
        let pos = Pos {
          row: self.row(),
          col,
        };
        let start_len = self.lines[row].len();

        self.insert_lines_at(pos, Lines(lines));

        let     end_len = self.lines[row].len();
        let mut delta   = end_len.saturating_sub(start_len);
        if let Anchor::Before = effective_anchor {
          delta = delta.saturating_sub(1);
        }
        if selection_start.is_some() {
          self.cursor.pos = Pos {
            row,
            col: col + content_len.saturating_sub(1),
          };
        } else if move_cursor {
          self.cursor.pos = self.offset_cursor(0, delta as isize);
        } else if content_len > 1 || effective_anchor == Anchor::After {
          self.cursor.pos = self.offset_cursor(0, 1);
        }
      }
      RegisterContent::Line(lines) => {
        let row = match anchor {
          Anchor::After  => self.row() + 1,
          Anchor::Before => self.row(),
        };
        for (i, line) in lines.iter().cloned().enumerate() {
          self.lines.insert(row + i, line);
          self.set_row(row + i);
        }
      }
      RegisterContent::Block(_) => unimplemented!(),
      RegisterContent::Macro(keys) => {
        // Pasting a macro: render to vim-style text and paste as a single
        // span line. Mirrors vim, where macros and text registers are
        // string-equivalent on paste.
        let rendered: ShStr = keys
          .iter()
          .fold(util::scratch_buf(), |mut buf, key| {
            buf.extend_from_slice(key.as_vim_seq().as_bytes());
            buf
          })
          .into();
        let mut line = Line::default();
        line.push_str(&rendered.to_str_lossy());
        let pos = Pos {
          row: self.row(),
          col: match effective_anchor {
            Anchor::After  => (self.col() + 1).min(self.cur_line().len()),
            Anchor::Before => self.col(),
          },
        };
        self.insert_lines_at(pos, Lines(vec![line]));
      }
      RegisterContent::Empty => {}
    }
    Ok(())
  }
  fn break_line_verb(&mut self, anchor: Anchor) {
    match anchor {
      Anchor::After => {
        let row    = self.row();
        let target = (row + 1).min(self.lines.len());
        self.lines.insert(target, Line::default());

        let     (start, _) = self.indent_levels_for_row(target);
        let     line       = self.line_mut(target);
        let mut col        = 0;
        for tab in std::iter::repeat_n(Grapheme::from('\t'), start) {
          line.insert(0, tab);
          col += 1;
        }

        self.cursor.pos = Pos { row: row + 1, col };
      }
      Anchor::Before => {
        let row = self.row();
        self.lines.insert(row, Line::default());

        let     (start, _) = self.indent_levels_for_row(row);
        let     line       = self.line_mut(row);
        let mut col        = 0;
        for tab in std::iter::repeat_n(Grapheme::from('\t'), start) {
          line.insert(0, tab);
          col += 1;
        }

        self.cursor.pos = Pos { row, col };
      }
    }
  }
  /// Reshape the active selection to span a text object, anchoring at its
  /// start and putting the cursor at its end. Used when a text object is given
  /// in visual mode, where it selects the object rather than moving the cursor.
  fn select_text_object(&mut self, motion: &MotionKind) {
    match motion {
      MotionKind::Char {
        start,
        end,
        inclusive,
      } => {
        self.set_select_anchor(*start);
        self.set_cursor(*end);
        // A charwise visual selection always includes the grapheme under the
        // cursor, so for an exclusive object end (e.g. `i(`, `i"`), step the
        // cursor back one grapheme onto the last included character.
        if !*inclusive {
          let back = self.offset_cursor_wrapping(0, -1);
          self.set_cursor(back);
        }
      }
      MotionKind::Line { start, end, .. } => {
        let end_col = self.lines.get(*end).map_or(0, Line::len).saturating_sub(1);
        self.set_select_anchor(Pos {
          row: *start,
          col: 0,
        });
        self.set_cursor(Pos {
          row: *end,
          col: end_col,
        });
      }
      MotionKind::Block { .. } => {}
    }
  }

  fn swap_visual_anchor(&mut self) {
    let cur_pos = self.cursor.pos;
    let new_anchor;
    {
      let Some(select) = self.select_mode.as_mut() else {
        return;
      };
      match select {
        SelectMode::Block(select_anchor)
        | SelectMode::Line(select_anchor)
        | SelectMode::Char(select_anchor) => {
          new_anchor = *select_anchor;
          *select_anchor = cur_pos;
        }
      }
    }

    self.set_cursor(new_anchor);
  }
  fn join_lines(&mut self, cmd: &EditCmd, count: usize) -> ShResult<()> {
    let     old_exclusive = self.cursor.exclusive;
    let mut row           = self.row();
    let mut count         = count;
    let range = match self.eval_motion(cmd)? {
      Some(MotionKind::Line { start, end, .. }) => Some((start, end)),
      Some(MotionKind::Char { start, end, .. }) => Some((start.row, end.row)),
      Some(MotionKind::Block { .. })            => return Ok(()),
      None => match self.select_range() {
        Some(Motion::LineRange(s_addr, e_addr)) => {
          let s = self
            .resolve_line_addr(&s_addr)
            .ok()
            .flatten()
            .unwrap_or(self.row());
          let e = self
            .resolve_line_addr(&e_addr)
            .ok()
            .flatten()
            .unwrap_or(self.row());
          Some((s, e))
        }
        Some(Motion::CharRange(s, e) | Motion::BlockRange(s, e)) => Some((s.row, e.row)),
        _ => None,
      },
    };
    if let Some((start_row, end_row)) = range {
      let (s, e) = util::ordered(start_row, end_row);
      count = (e - s).max(1);
      row = s;
    }
    self.cursor.exclusive = false;
    for _ in 0..count {
      let target_pos = Pos {
        row,
        col: self.offset_col(row, isize::MAX),
      };
      if row == self.lines.len() - 1 {
        break;
      }

      let mut next_line       = self.lines.remove(row + 1).trim_start();
      let     this_line       = self.line_mut(row);
      let     this_has_ws     = this_line.0.last().is_some_and(Grapheme::is_ws);
      let     join_with_space = !this_has_ws && !this_line.is_empty() && !next_line.is_empty();

      if join_with_space {
        next_line.insert_char(0, ' ');
      }

      this_line.append(&mut next_line);
      self.set_cursor(target_pos);
    }

    self.cursor.exclusive = old_exclusive;
    Ok(())
  }
  fn insert_char_verb(&mut self, cmd: &EditCmd, ch: char) -> ShResult<()> {
    self.insert(Grapheme::from(ch));
    if let Some(motion) = self.eval_motion(cmd)? {
      self.apply_motion(&motion)?;
    }
    Ok(())
  }
  fn indent(&mut self, cmd: &EditCmd) -> ShResult<()> {
    self.alter_indentation(cmd, true)
  }
  fn dedent(&mut self, cmd: &EditCmd) -> ShResult<()> {
    self.alter_indentation(cmd, false)
  }
  fn alter_indentation(&mut self, cmd: &EditCmd, is_indent: bool) -> ShResult<()> {
    let Some(motion) = self.eval_motion(cmd)? else {
      return Ok(());
    };
    let lines = match motion {
      MotionKind::Char { start, end, .. } => self.line_iter_mut(util::ordered(start.row, end.row)),
      MotionKind::Line { start, end, .. } => self.line_iter_mut(util::ordered(start, end)),
      MotionKind::Block { .. }            => unimplemented!(),
    };
    let mut col_offset = 0;
    for line in lines {
      if is_indent {
        line.insert(0, Grapheme::from('\t'));
        col_offset += 1;
      } else if line.0.first().is_some_and(|c| c.as_char() == Some('\t')) {
        line.0.remove(0);
        col_offset -= 1;
      }
    }
    self.cursor.pos = self.cursor.pos.col_add_signed(col_offset);
    Ok(())
  }
  fn equalize_verb(&mut self, cmd: &EditCmd) -> ShResult<()> {
    let Some(motion) = self.eval_motion(cmd)? else {
      return Ok(());
    };
    let line_nums = match motion {
      MotionKind::Char { start, end, .. } => {
        let (s, e) = util::ordered(start.row, end.row);
        s..=e
      }
      MotionKind::Line { start, end, .. } => {
        let (s, e) = util::ordered(start, end);
        s..=e
      }
      MotionKind::Block { .. } => unimplemented!(),
    };
    let line_nums: Vec<usize> = line_nums.collect();
    self.equalize_rows(line_nums);
    Ok(())
  }
  fn report_position(&mut self) {
    let num_lines       = self.lines.len();
    let row             = self.row() + 1;
    let col             = self.col() + 1;
    let total_graphemes = self.count_graphemes();
    let (left, _)       = self.lines.clone().split_lines(self.cursor.pos);
    let total_in_left   = left.iter().map(Line::len).sum::<usize>();
    let percentage = if total_graphemes > 0 {
      (total_in_left as f64 / total_graphemes as f64) * 100.0
    } else {
      100.0
    }
    .round() as usize;

    status_msg!("line: {row}/{num_lines}, col: {col} --{percentage}%--");
  }
  fn transpose_char(&mut self) {
    let Pos { row, col: c_col } = self.cursor.pos;
    let prev_char = Pos {
      row,
      col: c_col.saturating_sub(1),
    };

    let Some(gr) = self.remove_at(prev_char) else {
      return;
    };

    self.insert_at(self.cursor.pos, gr);
    self.cursor.pos = self.cursor.pos.col_add(1);
  }
  fn transpose_word(&mut self) {
    // Find the word at/after cursor
    let this_word = if self.cursor_on_ws() {
      let pos = self.eval_word_motion(1, To::Start, Word::Normal, Direction::Forward, false, false);
      let MotionKind::Char { end, .. } = pos else {
        unreachable!()
      };
      end
    } else {
      self.cursor.pos
    };
    let Some(MotionKind::Char {
      start,
      end,
      inclusive,
    }) = self.text_obj_word(this_word, Word::Normal, Bound::Inside)
    else {
      return;
    };
    let end            = if inclusive { end.col_add(1) } else { end };
    let this_word_span = (start, end);

    let back_count     = if self.cursor_on_ws() { 1 } else { 2 };

    let MotionKind::Char { end, .. } = self.eval_word_motion(
      back_count,
      To::Start,
      Word::Normal,
      Direction::Backward,
      false,
      false,
    ) else {
      return;
    };

    let Some(MotionKind::Char {
      start,
      end,
      inclusive,
    }) = self.text_obj_word(end, Word::Normal, Bound::Inside)
    else {
      return;
    };
    let end            = if inclusive { end.col_add(1) } else { end };
    let prev_word_span = (start, end);

    // Bail if the spans overlap or are the same word
    if prev_word_span.0 >= this_word_span.0 {
      return;
    }

    // Yank both words non-destructively
    let this_content = self.yank_span(this_word_span, false);
    let prev_content = self.yank_span(prev_word_span, false);

    // Compute lengths before we move the content vecs
    let this_content_len: usize =
      this_content.iter().map(Line::len).sum::<usize>() + this_content.len().saturating_sub(1);
    let prev_content_len: usize =
      prev_content.iter().map(Line::len).sum::<usize>() + prev_content.len().saturating_sub(1);

    // Remove later word first so earlier positions stay valid
    self.extract_span(this_word_span, false);
    self.insert_lines_at(this_word_span.0, prev_content);

    // Remove earlier word (its positions are unaffected by later changes)
    self.extract_span(prev_word_span, false);
    self.insert_lines_at(prev_word_span.0, this_content);

    // Cursor goes after the later word, which now holds prev_content.
    // The later word's start shifted by the size difference from
    // replacing the earlier word with different-length content.
    let shift = this_content_len as isize - prev_content_len as isize;
    let new_later_start = Pos {
      row: this_word_span.0.row,
      col: (this_word_span.0.col as isize + shift) as usize,
    };
    self.set_cursor(new_later_start);
    self.cursor.pos = self.offset_cursor_wrapping(0, prev_content_len as isize);
  }
  fn format_adjusted(word: &str, inc: i64) -> Option<String> {
    if word.starts_with("0x") {
      let body    = word.strip_prefix("0x").unwrap();
      let width   = body.len();
      let num     = i64::from_str_radix(body, 16).ok()?;
      let new_num = num + inc;

      Some(format!("0x{new_num:0>width$x}"))
    } else if word.starts_with("0b") {
      let body    = word.strip_prefix("0b").unwrap();
      let width   = body.len();
      let num     = i64::from_str_radix(body, 2).ok()?;
      let new_num = num + inc;

      Some(format!("0b{new_num:0>width$b}"))
    } else if word.starts_with("0o") {
      let body    = word.strip_prefix("0o").unwrap();
      let width   = body.len();
      let num     = i64::from_str_radix(body, 8).ok()?;
      let new_num = num + inc;

      Some(format!("0o{new_num:0>width$o}"))
    } else if let Ok(num) = word.parse::<i64>() {
      // Base-10 numbers track the natural width of the result — no
      // leading-zero padding. Hex / octal / binary above DO pad to
      // the original field width, since those forms commonly carry
      // semantic width (`0x00ff` is structurally different from
      // `0xff` even if numerically equal).
      let new_num = num + inc;
      Some(format!("{new_num}"))
    } else {
      None
    }
  }
  fn adjust_number(&mut self, inc: i64) {
    let (s, e) = if let Some(range) = self.select_range() {
      match range {
        Motion::CharRange(s, e) => (s, e),
        _ => return,
      }
    } else if let Some((s, e)) = self.number_at_cursor() {
      (s, e)
    } else {
      return;
    };

    let word = self.pos_slice_str(s, e);

    let Some(num_fmt) = Self::format_adjusted(&word, inc) else {
      return;
    };

    self.replace_range((s, e), &num_fmt);
    self.cursor.pos.col -= 1;
  }
}
