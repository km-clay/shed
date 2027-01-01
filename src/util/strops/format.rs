//! `printf`-style formatting engine.
//!
//! Handles the `%[flags][width][.prec]` grammar, literal/escape handling, and field padding/justification.
//! A [`StrFmt`] implementor supplies the specifier *set*, which contains conversion letters and rendering logic.

use bitflags::bitflags;
use bstr::ByteSlice;

use crate::{
  errln, match_loop, sherr,
  state::vars::ShStr,
  util::{
    self,
    error::ShResult,
    strops::{ByteCursor, ParseBytes},
    ui,
  },
};

use super::SliceCursor;

bitflags! {
  #[derive(Debug, Clone, Default, Copy, PartialEq, Eq)]
  pub(crate) struct FmtFlags: u8 {
    const LEFT  = 1 << 0;
    const ZERO  = 1 << 1;
    const PLUS  = 1 << 2;
    const SPACE = 1 << 3;
    const ALT   = 1 << 4;
    const TRIM  = 1 << 5;
  }
}

/// A width or precision
///
/// `Static`  -> literal count baked into the format string
/// `Dynamic` -> pulled from source at runtime
#[derive(Debug, Clone, Copy)]
pub(crate) enum Count {
  Static(usize),
  Dynamic,
}

/// The parsed `%[flags][width][.prec]` prefix, handed to `render`.
#[derive(Debug, Clone, Copy)]
pub(crate) struct FieldParams {
  flags    : FmtFlags,
  width    : Option<Count>,
  precision: Option<Count>,
}

impl FieldParams {
  pub(crate) fn flags(&self) -> FmtFlags {
    self.flags
  }

  pub(crate) fn width(&self) -> Option<&Count> {
    self.width.as_ref()
  }

  pub(crate) fn precision(&self) -> Option<&Count> {
    self.precision.as_ref()
  }
}

#[derive(Debug, Clone, Copy)]
pub(crate) enum NumPrefix {
  Sign(Sign),
  Base(Base),
}

impl NumPrefix {
  pub(crate) fn new(sign: Option<Sign>, base: Option<Base>) -> Option<Self> {
    sign.map(Self::Sign).or_else(|| base.map(Self::Base))
  }
  pub(crate) fn marker(self) -> &'static [u8] {
    match self {
      NumPrefix::Sign(Sign::Plus)             => b"+",
      NumPrefix::Sign(Sign::Minus)            => b"-",
      NumPrefix::Sign(Sign::Space)            => b" ",
      NumPrefix::Base(Base::Hex(Case::Upper)) => b"0X",
      NumPrefix::Base(Base::Hex(Case::Lower)) => b"0x",
      NumPrefix::Base(Base::Octal)            => b"0",
    }
  }
}

#[derive(Debug, Clone, Copy)]
pub(crate) enum Case {
  Upper,
  Lower,
}

#[derive(Debug, Clone, Copy)]
pub(crate) enum Base {
  Hex(Case),
  Octal,
}

#[derive(Debug, Clone, Copy)]
pub(crate) enum Sign {
  Plus,
  Minus,
  Space,
}

impl From<Sign> for u8 {
  fn from(value: Sign) -> Self {
    match value {
      Sign::Plus  => b'+',
      Sign::Minus => b'-',
      Sign::Space => b' ',
    }
  }
}

pub(crate) enum FieldKind {
  Numeric {
    prefix  : Option<NumPrefix>,
    zero_pad: bool,
  },
  String,
  Styled, // uses display width for padding, instead of char count
  Raw,    // no padding applied, used for literal segments
}

/// One rendered directive, before width padding
pub(crate) struct Field {
  body: ShStr,
  kind: FieldKind,
}

impl Field {
  pub(crate) fn body(&self) -> &ShStr {
    &self.body
  }

  pub(crate) fn kind(&self) -> &FieldKind {
    &self.kind
  }
}

impl Field {
  pub(crate) fn string(body: ShStr) -> Self {
    let body = body;
    Self {
      body,
      kind: FieldKind::String,
    }
  }
  pub(crate) fn styled(body: ShStr) -> Self {
    let body = body;
    Self {
      body,
      kind: FieldKind::Styled,
    }
  }
  pub(crate) fn raw(body: ShStr) -> Self {
    let body = body;
    Self {
      body,
      kind: FieldKind::Raw,
    }
  }
  pub(crate) fn numeric(body: ShStr, sign: Option<Sign>, base: Option<Base>) -> Self {
    Self::numeric_padded(body, sign, base, true)
  }
  pub(crate) fn numeric_padded(
    body: ShStr,
    sign: Option<Sign>,
    base: Option<Base>,
    zero_pad: bool,
  ) -> Self {
    let body = body;
    Self {
      body,
      kind: FieldKind::Numeric {
        prefix: NumPrefix::new(sign, base),
        zero_pad,
      },
    }
  }
}

/// A trait for a set of conversion specifiers and their rendering logic.
///
/// Based on the formatting logic of `printf` - implementors define a `Source` that provides
/// values, and a `Conv` that defines a set of conversion letters.
///
/// The engine handles parsing the format string and applying width/precision/padding.
pub(crate) trait StrFmt {
  /// Where values come from. Arg iterator for `printf`, `&FileInfo` for `stat -c`, etc.
  type Source;
  /// The parsed conversion token (letter(s) after the field parameters)
  type Conv;

  /// Consume the conversion letter(s) at `cur` into a `Conv`.
  ///
  /// Owns this step so multi-char specifiers work (`%Hd` for stat, `%(fmt)T` for `printf`).
  fn parse_conv(&self, cur: &mut SliceCursor) -> ShResult<Self::Conv>;

  fn width_limit(&self, _conv: &Self::Conv) -> usize {
    u16::MAX as usize
  }

  /// Render one directive against the source.
  ///
  /// Applies precision itself; the engine applies width afterward.
  fn render(
    &self,
    conv: &Self::Conv,
    field: &FieldParams,
    src: &mut Self::Source,
  ) -> ShResult<Field>;

  fn is_present(&self, field: &Field) -> bool {
    match field.kind() {
      FieldKind::Raw | FieldKind::String => !field.body().is_empty(),

      FieldKind::Styled => ui::calc_str_width(&field.body().to_str_lossy()) != 0,

      FieldKind::Numeric { .. } => field
        .body()
        .as_bytes()
        .iter()
        .any(|b| b.is_ascii_hexdigit() && *b != b'0'),
    }
  }

  /// A hook for operating on literal runs before pushing as a segment
  ///
  /// This is used by `printf` to expand ANSI-C escapes in the format string, for instance.
  /// Returns the literal untouched by default.
  fn expand_literal(&self, literal: ShStr) -> ShStr {
    literal
  }

  fn take_count(&self, _src: &mut Self::Source) -> ShResult<isize> {
    Err(sherr!(InternalErr, "dynamic width not supported here"))
  }
}

enum RenderResult {
  NoRender,
  Any,
  All,
}

impl RenderResult {
  fn any_rendered(&self) -> bool {
    matches!(self, RenderResult::Any | RenderResult::All)
  }
  fn all_rendered(&self) -> bool {
    matches!(self, RenderResult::All)
  }
}

enum Segment<C> {
  Literal(ShStr),
  Spec(FieldParams, C),
  AnyGroup(FieldParams, Box<[Segment<C>]>),
  AllGroup(FieldParams, Box<[Segment<C>]>),
}

/// `printf`-style formatting engine.
///
/// Made generic so that many builtins can re-use the same internal formatting logic
/// Requires an implementor of [`StrFmt`] and a format string.
/// [`StrFormatter::render()`] requires a source of values to format, which is also defined by the [`StrFmt`] implementor.
pub(crate) struct StrFormatter<'s, S: StrFmt> {
  set     : &'s S,
  segments: Box<[Segment<S::Conv>]>,
}

impl<'s, S: StrFmt> StrFormatter<'s, S> {
  pub(crate) fn parse(set: &'s S, fmt: &[u8]) -> ShResult<Self> {
    let mut cursor   = SliceCursor::new(fmt);
    let     segments = Self::parse_segments(set, &mut cursor, None)?;
    Ok(Self {
      set,
      segments: segments.into_boxed_slice(),
    })
  }

  fn parse_segments(
    set: &'s S,
    cur: &mut SliceCursor,
    closer: Option<char>,
  ) -> ShResult<Vec<Segment<S::Conv>>> {
    let mut segments: Vec<Segment<S::Conv>> = Vec::new();
    let mut literal = vec![];

    let push_lit = |l: &mut Vec<u8>, s: &mut Vec<Segment<S::Conv>>| {
      if !l.is_empty() {
        let lit = set.expand_literal(std::mem::take(l).into());
        s.push(Segment::Literal(lit));
      }
    };

    match_loop!(cur.next_byte() => byte, {
      b'%' => {
        match cur.peek_byte() {
          None                    => {             literal.push(byte); continue; }
          Some(b'%')              => { cur.bump(); literal.push(byte); continue; }
          Some(b @ (b']' | b'}')) => {
            let b = b as char;
            match closer {
              Some(exp) if exp == b => {
                cur.bump();
                push_lit(&mut literal, &mut segments);
                return Ok(segments);
              }
              Some(exp) => return Err(sherr!(ParseErr, "expected '%{exp}' to close this group, found '%{b}'")),
              None      => return Err(sherr!(ParseErr, "unmatched '%{b}' in format string"                  )),
            }
          }
          _ => ()
        }

        let fields = Self::parse_fields(cur)?;

        match cur.peek_byte() {
          Some(b @ (b'[' | b'{')) => {
            push_lit(&mut literal, &mut segments);
            cur.bump();

            let inner = match b {
              b'[' => Self::parse_segments(set, cur, Some(']'))?,
              b'{' => Self::parse_segments(set, cur, Some('}'))?,
              _    => unreachable!()
            };

            let seg = match b {
              b'[' => Segment::AllGroup(fields, inner.into_boxed_slice()),
              b'{' => Segment::AnyGroup(fields, inner.into_boxed_slice()),
              _    => unreachable!()
            };

            segments.push(seg);
          }
          _ => {
            push_lit(&mut literal, &mut segments);
            let conv = set.parse_conv(cur)?;
            segments.push(Segment::Spec(fields, conv));
          }
        }
      }
      _ => literal.push(byte),
    });

    if let Some(exp) = closer {
      let (opener, closer) = match exp {
        ']' => ("%[", "%]"),
        '}' => ("%{", "%}"),
        _   => unreachable!(),
      };
      return Err(sherr!(ParseErr, "unmatched '{opener}' in format string, expected '{closer}'"));
    }

    push_lit(&mut literal, &mut segments);

    Ok(segments)
  }

  fn parse_fields(cur: &mut SliceCursor) -> ShResult<FieldParams> {
    Ok(FieldParams {
      flags    : Self::parse_flags(cur)?,
      width    : Self::parse_width(cur)?,
      precision: Self::parse_prec(cur)?,
    })
  }
  fn parse_prec(cur: &mut SliceCursor) -> ShResult<Option<Count>> {
    if !cur.bump_if_eq(b'.') {
      return Ok(None);
    }
    Ok(Some(Self::parse_width(cur)?.unwrap_or(Count::Static(0))))
  }
  fn parse_width(cur: &mut SliceCursor) -> ShResult<Option<Count>> {
    match cur.peek_byte() {
      Some(b'*') => {
        cur.bump();
        Ok(Some(Count::Dynamic))
      }
      Some(b'0'..=b'9') => {
        let width = Self::parse_uint(cur)?;
        Ok(Some(Count::Static(width)))
      }
      _ => Ok(None),
    }
  }

  fn parse_uint(cur: &mut SliceCursor) -> ShResult<usize> {
    let mut digits = util::scratch_buf();
    while let Some(b) = cur.next_byte_if(|b| b.is_ascii_digit()) {
      digits.push(b);
    }

    let digits = ShStr::from(digits);

    let width = digits
      .parse_bytes::<usize>()
      .map_err(|()| sherr!(ParseErr, "invalid width: '{digits}'"))?;

    Ok(width)
  }

  fn parse_flags(cur: &mut SliceCursor) -> ShResult<FmtFlags> {
    let mut flags = FmtFlags::empty();

    match_loop!(cur.peek_byte() => b, {
      b'-' => { flags |= FmtFlags::LEFT; cur.bump();  }
      b'+' => { flags |= FmtFlags::PLUS; cur.bump();  }
      b' ' => { flags |= FmtFlags::SPACE; cur.bump(); }
      b'#' => { flags |= FmtFlags::ALT; cur.bump();   }
      b'0' => { flags |= FmtFlags::ZERO; cur.bump();  }
      b'^' => { flags |= FmtFlags::TRIM; cur.bump();  }
      _ => break
    });

    Ok(flags)
  }

  pub(crate) fn has_specs(&self) -> bool {
    Self::any_spec(&self.segments)
  }

  pub(crate) fn specs(&self) -> Vec<&S::Conv> {
    let mut found = Vec::new();
    Self::collect_specs(&self.segments, &mut found);
    found
  }

  fn collect_specs<'c>(segments: &'c [Segment<S::Conv>], found: &mut Vec<&'c S::Conv>) {
    for segment in segments {
      match segment {
        Segment::Literal(_)    => (),
        Segment::Spec(_, conv) => found.push(conv),
        Segment::AnyGroup(_, inner) | Segment::AllGroup(_, inner) => {
          Self::collect_specs(inner, found);
        }
      }
    }
  }

  fn any_spec(segments: &[Segment<S::Conv>]) -> bool {
    segments.iter().any(|s| match s {
      Segment::Literal(_) => false,
      Segment::Spec(_, _) => true,
      Segment::AnyGroup(_, inner) | Segment::AllGroup(_, inner) => Self::any_spec(inner),
    })
  }

  /// Render the format string against a source of values, producing a byte vector.
  pub(crate) fn render(&self, src: &mut S::Source, out: &mut Vec<u8>) -> ShResult<()> {
    self.render_segments(&self.segments, src, out)?;
    Ok(())
  }

  fn render_segments(
    &self,
    segments: &[Segment<S::Conv>],
    src: &mut S::Source,
    out: &mut Vec<u8>,
  ) -> ShResult<Option<RenderResult>> {
    let mut seg_result = None;

    let mut update_result = |present: bool| match seg_result {
      None if present  => seg_result = Some(RenderResult::All),
      None if !present => seg_result = Some(RenderResult::NoRender),

      Some(RenderResult::NoRender) if present => seg_result = Some(RenderResult::Any),
      Some(RenderResult::All) if !present     => seg_result = Some(RenderResult::Any),
      _ => (),
    };

    for seg in segments {
      match seg {
        Segment::Literal(b) => {
          out.extend_from_slice(b);
        }
        Segment::Spec(field, conv) => {
          let field    = self.resolve_counts(field, src, Some(conv))?;
          let rendered = self.set.render(conv, &field, src)?;
          pad_and_render(&rendered, &field, out);

          update_result(self.set.is_present(&rendered));
        }
        seg @ (Segment::AnyGroup(field, inner) | Segment::AllGroup(field, inner)) => {
          let mut buf = vec![];

          let should_render = match seg {
            Segment::AnyGroup(_, _) => self
              .render_segments(inner, src, &mut buf)?
              .is_none_or(|r| r.any_rendered()),
            Segment::AllGroup(_, _) => self
              .render_segments(inner, src, &mut buf)?
              .is_none_or(|r| r.all_rendered()),
            _ => unreachable!(),
          };

          let mut buf = ShStr::from(buf);

          if should_render {
            let params = self.resolve_counts(field, src, None)?;

            if params.flags().contains(FmtFlags::TRIM) {
              buf = buf.trim().into();
            };

            pad_and_render(&Field::string(buf), &params, out);
          }

          update_result(should_render);
        }
      }
    }

    Ok(seg_result)
  }

  fn resolve_counts(
    &self,
    field: &FieldParams,
    src: &mut S::Source,
    conv: Option<&S::Conv>,
  ) -> ShResult<FieldParams> {
    const MAX_FIELD: usize = u16::MAX as usize;
    let     max   = conv.map_or(MAX_FIELD, |c| self.set.width_limit(c));

    let mut flags = field.flags();

    let w_count: Option<usize> = match field.width() {
      Some(Count::Static(w)) => Some(*w),
      Some(Count::Dynamic) => {
        let n = self.set.take_count(src)?;
        if n < 0 {
          flags |= FmtFlags::LEFT;
        }
        Some(n.unsigned_abs())
      }
      None => None,
    };

    let p_count: Option<usize> = match field.precision() {
      Some(Count::Static(p)) => Some(*p),
      Some(Count::Dynamic) => {
        let n = self.set.take_count(src)?;
        (n >= 0).then_some(n as usize)
      }
      None => None,
    };

    let width = w_count.map(|w| clamp_count("width", w, max));
    let prec  = p_count.map(|p| clamp_count("precision", p, MAX_FIELD));

    Ok(FieldParams {
      flags,
      width,
      precision: prec,
    })
  }
}

/// Pad a rendered [`Field`] to `params`' width and append it to `out`.
fn clamp_count(kind: &str, n: usize, max: usize) -> Count {
  if n > max {
    errln!("shed: warning: field {kind} {n} exceeds maximum of {max}, truncating");
  }
  Count::Static(n.min(max))
}

fn pad_and_render(field: &Field, params: &FieldParams, out: &mut Vec<u8>) {
  let body = field.body();
  if let FieldKind::Raw = field.kind() {
    out.extend_from_slice(body);
    return;
  }
  let (sign, zero_ok): (Option<&[u8]>, bool) = match field.kind() {
    FieldKind::String | FieldKind::Styled | FieldKind::Raw => (None, false),
    FieldKind::Numeric { prefix, zero_pad } => (prefix.map(NumPrefix::marker), *zero_pad),
  };

  let Some(Count::Static(width)) = params.width().copied() else {
    if let Some(sign) = sign {
      out.extend_from_slice(sign);
    }
    out.extend_from_slice(body);
    return;
  };

  let measured = match field.kind() {
    FieldKind::Styled => util::ui::calc_str_width(&body.to_str_lossy()),
    _ => body.chars().count(),
  };
  let total = sign.map_or(0, <[u8]>::len) + measured;
  if total >= width {
    if let Some(sign) = sign {
      out.extend_from_slice(sign);
    }
    out.extend_from_slice(body);
    return;
  }
  let pad   = width - total;
  let flags = params.flags();

  if flags.contains(FmtFlags::LEFT) {
    if let Some(sign) = sign {
      out.extend_from_slice(sign);
    }
    out.extend_from_slice(body);
    out.resize(out.len() + pad, b' ');
  } else if zero_ok && flags.contains(FmtFlags::ZERO) {
    if let Some(sign) = sign {
      out.extend_from_slice(sign);
    }
    out.resize(out.len() + pad, b'0');
    out.extend_from_slice(body);
  } else {
    out.resize(out.len() + pad, b' ');
    if let Some(sign) = sign {
      out.extend_from_slice(sign);
    }
    out.extend_from_slice(body);
  }
}
