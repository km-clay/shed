use itertools::Itertools;

use crate::{
  expand::Word,
  opt, procio, sherr,
  state::vars::ShStr,
  util::{
    self,
    error::{ShResult, ShResultExt},
  },
  varstr,
};

use super::{opt::OptSpec, printf::FloatFormat};

enum Range {
  Int { first: i64, inc: i64, last: i64 },
  Float { first: f64, inc: f64, last: f64 },
}

fn decimal_places(word: &Word) -> usize {
  let bytes = word.as_bytes();
  match bytes.iter().position(|b| *b == b'.') {
    Some(dot) => bytes[dot + 1..]
      .iter()
      .take_while(|b| b.is_ascii_digit())
      .count(),
    None => 0,
  }
}

fn int_arg(word: &Word, which: &str) -> ShResult<i64> {
  word
    .parse::<i64>()
    .map_err(|_| sherr!(ExecFail ? word.span(), "invalid {which} argument: {word}"))
}

fn float_arg(word: &Word, which: &str) -> ShResult<f64> {
  let value = word
    .parse::<f64>()
    .map_err(|_| sherr!(ExecFail ? word.span(), "invalid {which} argument: {word}"))?;

  if !value.is_finite() {
    return Err(sherr!(
      ExecFail ? word.span(),
      "{which} argument must be a finite number: {word}"
    ));
  }

  Ok(value)
}

fn parse_seq_args(
  first: Option<&Word>,
  inc: Option<&Word>,
  last: &Word,
) -> ShResult<(Range, usize)> {
  let operands = || [first, inc, Some(last)].into_iter().flatten();

  if operands().all(|word| word.parse::<i64>().is_ok()) {
    let last_n = int_arg(last, "last")?;
    let first_n = match first {
      Some(word) => int_arg(word, "first")?,
      None       => 1,
    };
    let inc_n = match inc {
      Some(word)              => int_arg(word, "increment")?,
      None if first.is_none() => 1,
      None => {
        if last_n > first_n {
          1
        } else {
          -1
        }
      }
    };

    return Ok((
      Range::Int {
        first: first_n,
        inc  : inc_n,
        last : last_n,
      },
      0,
    ));
  }

  let last_n = float_arg(last, "last")?;
  let first_n = match first {
    Some(word) => float_arg(word, "first")?,
    None       => 1.0,
  };
  let inc_n = match inc {
    Some(word)              => float_arg(word, "increment")?,
    None if first.is_none() => 1.0,
    None => {
      if last_n > first_n {
        1.0
      } else {
        -1.0
      }
    }
  };

  let precision = operands().map(decimal_places).max().unwrap_or(0);

  Ok((
    Range::Float {
      first: first_n,
      inc  : inc_n,
      last : last_n,
    },
    precision,
  ))
}

fn pad_zeros(text: &ShStr, width: usize) -> ShStr {
  let len = text.len();
  if len >= width {
    return text.clone();
  }

  let mut padded = vec![b'0'; width - len];
  padded.extend_from_slice(text.as_bytes());
  ShStr::from(padded)
}

pub(super) struct Seq;
impl super::Builtin for Seq {
  fn opts(&self) -> Vec<OptSpec> {
    vec![
      opt!("format"      | b'f', 1),
      opt!("separator"   | b's', 1),
      opt!("equal-width" | b'w'   ),
    ]
  }
  fn execute(&self, args: super::BuiltinArgs) -> ShResult<()> {
    let arg_vec = args.arguments().collect_vec();

    let format  = args.opt_value("format");
    let sep = args
      .opt_value("separator")
      .unwrap_or_else(|| ShStr::from("\n"));
    let equal_width = args.has_opt("equal-width");

    if format.is_some() && equal_width {
      return Err(sherr!(
        ExecFail @ args.cmd_span(),
        "a format string cannot be combined with equal-width output"
      ));
    }

    // 1 arg  -> 'from 1 to <arg>'
    // 2 args -> 'from <arg1> to <arg2>, with step 1'
    // 3 args -> 'from <arg1> to <arg3>, with step <arg2>'
    let (first, inc, last) = match arg_vec.len() {
      0 => return Err(sherr!(ExecFail @ args.cmd_span(), "expected at least one argument")),

      1 => (None, None, arg_vec[0]),             // `seq 10`
      2 => (Some(arg_vec[0]), None, arg_vec[1]), // `seq 1 10`
      3 => (Some(arg_vec[0]), Some(arg_vec[1]), arg_vec[2]), // `seq 1 2 10`

      _ => return Err(sherr!(ExecFail @ args.cmd_span(), "too many arguments")),
    };

    let (range, precision) = parse_seq_args(first, inc, last).promote_err(args.cmd_span())?;

    let float_fmt = match &format {
      Some(fmt) => Some(FloatFormat::parse(fmt.as_bytes(), Some(args.cmd_span()))?),
      None      => None,
    };

    let zero_inc = match &range {
      Range::Int { inc, .. }   => *inc == 0,
      Range::Float { inc, .. } => *inc == 0.0,
    };

    if zero_inc {
      // if inc is not 1 or -1, we know arg_vec[1] exists and refers to the increment
      let span = arg_vec[1].span().unwrap_or(args.cmd_span());
      return Err(sherr!(ExecFail @ span, "increment must be non-zero"));
    }

    if arg_vec.len() == 3 {
      // inc must be negative if the sequence descends
      // and it must be positive if the sequence ascends
      let (needs_negative, needs_positive) = match &range {
        Range::Int { first, inc, last } => (last < first && *inc > 0, last > first && *inc < 0),
        Range::Float { first, inc, last } => {
          (last < first && *inc > 0.0, last > first && *inc < 0.0)
        }
      };

      if needs_negative {
        return Err(
          sherr!(ExecFail @ args.cmd_span(), "increment must be negative when last < first"),
        );
      } else if needs_positive {
        return Err(
          sherr!(ExecFail @ args.cmd_span(), "increment must be positive when last > first"),
        );
      }
    }

    let plain = |value: f64| varstr!("{value:.*}", precision);

    let width = if equal_width {
      match &range {
        Range::Int { first, last, .. }   => varstr!("{first}").len().max(varstr!("{last}").len()),
        Range::Float { first, last, .. } => plain(*first).len().max(plain(*last).len()),
      }
    } else {
      0
    };

    let mut printed = false;
    let mut emit = |text: &ShStr| {
      if printed {
        procio::out_bytes(&sep);
      } else {
        printed = true;
      }
      procio::out_bytes(&pad_zeros(text, width));
    };

    match range {
      Range::Int { first, inc, last } => {
        let mut acc        = first;
        let     keep_going = |acc| if inc > 0 { acc <= last } else { acc >= last };

        while keep_going(acc) {
          let text = match &float_fmt {
            Some(fmt) => fmt.render(acc as f64)?,
            None      => varstr!("{acc}"),
          };
          emit(&text);

          acc = match acc.checked_add(inc) {
            Some(next) => next,
            None       => break,
          }
        }
      }

      Range::Float { first, inc, last } => {
        let mut step       = 0i64;
        let     keep_going = |acc| if inc > 0.0 { acc <= last } else { acc >= last };

        loop {
          let acc = first + (step as f64) * inc;
          if !keep_going(acc) {
            break;
          }

          let text = match &float_fmt {
            Some(fmt) => fmt.render(acc)?,
            None      => plain(acc),
          };
          emit(&text);

          step = match step.checked_add(1) {
            Some(next) => next,
            None       => break,
          }
        }
      }
    }

    if printed {
      procio::out_bytes(b"\n");
    }

    util::with_status(0)
  }
}

#[cfg(test)]
mod tests {
  use crate::state::Shed;
  use crate::tests::testutil::{TestGuard, test_input};

  crate::test_input! {
    ascending            : "seq 3"                  => "1\n2\n3\n";
    explicit_first       : "seq 1 3"                => "1\n2\n3\n";
    explicit_increment   : "seq 1 1 3"              => "1\n2\n3\n";
    single_value         : "seq 1"                  => "1\n";
    first_equals_last    : "seq 5 5"                => "5\n";
    negative_operands    : "seq -2 2"               => "-2\n-1\n0\n1\n2\n";
    strided              : "seq 1 2 10"             => "1\n3\n5\n7\n9\n";

    // One operand is always ascending, so a target below 1 is an empty range
    // rather than a descent (GNU parity; keeps `for i in $(seq $n)` empty at 0).
    empty_range          : "seq 0"                  => "";
    empty_range_negative : "seq -3"                 => "";

    // Two operands default the increment by direction: a shed extension, where
    // GNU prints nothing.
    descending_default   : "seq 10 7"               => "10\n9\n8\n7\n";
    descending_explicit  : "seq 10 -3 1"            => "10\n7\n4\n1\n";
    descending_float     : "seq 2.0 -0.5 0.5"       => "2.0\n1.5\n1.0\n0.5\n";

    // Output precision comes from the operands' decimal places, not the values.
    float_one_place      : "seq 1 0.1 2"            => "1.0\n1.1\n1.2\n1.3\n1.4\n1.5\n1.6\n1.7\n1.8\n1.9\n2.0\n";
    float_two_places     : "seq 1 0.25 2"           => "1.00\n1.25\n1.50\n1.75\n2.00\n";
    float_from_first     : "seq 1.0 3"              => "1.0\n2.0\n3.0\n";
    float_trailing_zero  : "seq 1.50 1 3"           => "1.50\n2.50\n";
    exponent_is_integral : "seq 1e0 1 3"            => "1\n2\n3\n";

    // Values come from first + n*inc; accumulating would drop the endpoint here.
    float_keeps_endpoint : "seq 1 0.1 1.9"          => "1.0\n1.1\n1.2\n1.3\n1.4\n1.5\n1.6\n1.7\n1.8\n1.9\n";
    float_rounds_drift   : "seq 0 0.3 0.9"          => "0.0\n0.3\n0.6\n0.9\n";
    float_stops_short    : "seq 2 0.5 3.2"          => "2.0\n2.5\n3.0\n";

    equal_width_int      : "seq -w 8 11"            => "08\n09\n10\n11\n";
    equal_width_float    : "seq -w 9 0.5 10"        => "09.0\n09.5\n10.0\n";
    equal_width_fits     : "seq -w 8 0.5 9"         => "8.0\n8.5\n9.0\n";

    format_fixed         : "seq -f %.3f 1 3"        => "1.000\n2.000\n3.000\n";
    format_shortest      : "seq -f %g 0.5 0.5 1.5"  => "0.5\n1\n1.5\n";

    separator            : "seq -s , 3"             => "1,2,3\n";
    separator_single     : "seq -s , 1"             => "1\n";
    separator_empty      : "seq -s '' 3"            => "123\n";

    // i64 operands keep exact integer arithmetic past f64's 53-bit mantissa.
    beyond_mantissa      : "seq 9007199254740992 1 9007199254740994"
      => "9007199254740992\n9007199254740993\n9007199254740994\n";
    int_max_boundary     : "seq 9223372036854775806 1 9223372036854775807"
      => "9223372036854775806\n9223372036854775807\n";
  }

  fn fails(input: &str) {
    let _g = TestGuard::new();
    Shed::set_status(0);
    let result = test_input(input);
    let failed = result.is_err() || Shed::get_status() != 0;
    assert!(failed, "expected {input:?} to fail");
  }

  #[test]
  fn fails_helper_detects_success() {
    let _g = TestGuard::new();
    Shed::set_status(0);
    test_input("seq 3").unwrap();
    assert_eq!(Shed::get_status(), 0, "a valid seq must leave status 0");
  }

  #[test]
  fn rejects_bad_operands() {
    fails("seq");
    fails("seq abc");
    fails("seq 1 xyz 5");
    fails("seq 1 2 3 4");
  }

  #[test]
  fn rejects_zero_increment() {
    fails("seq 1 0 5");
    fails("seq 1.0 0.0 5.0");
  }

  #[test]
  fn rejects_increment_against_direction() {
    fails("seq 1 -1 10");
    fails("seq 10 1 1");
  }

  #[test]
  fn rejects_non_finite_operands() {
    fails("seq inf");
    fails("seq nan");
    fails("seq 1 nan 5");
  }

  #[test]
  fn rejects_bad_format() {
    fails("seq -f %d 1 3");
    fails("seq -f plain 1 3");
    fails("seq -f '%f %f' 1 3");
  }

  #[test]
  fn rejects_format_with_equal_width() {
    fails("seq -w -f %.2f 1 3");
  }
}
