//! Number, Math, and JSON.

use super::arg;
use crate::value::*;
use crate::vm::{number_to_string, Vm};

pub fn install(vm: &mut Vm) {
    install_number(vm);
    install_math(vm);
    install_json(vm);

    install_number_extra(vm);
}

/// `Number(value)` coercion: ToNumeric, then map a resulting BigInt to its
/// nearest Number (unlike ToNumber, which throws on BigInt).
fn number_from_value(vm: &mut Vm, v: &Value) -> Result<f64, Value> {
    match vm.to_numeric(v)? {
        Value::Number(n) => Ok(n),
        Value::BigInt(b) => Ok(num_traits::ToPrimitive::to_f64(b.as_ref()).unwrap_or(f64::NAN)),
        _ => Ok(f64::NAN),
    }
}

fn num_this(vm: &mut Vm, this: &Value) -> Result<f64, Value> {
    match this {
        Value::Number(n) => Ok(*n),
        Value::Object(o) => {
            if let Internal::Number(n) = &o.borrow().internal {
                Ok(*n)
            } else {
                Err(vm.throw_type("Number.prototype method called on non-number"))
            }
        }
        _ => Err(vm.throw_type("Number.prototype method called on non-number")),
    }
}

/// `ToIntegerOrInfinity` restricted enough for the digit arguments: NaN -> 0,
/// otherwise truncate toward zero (infinities pass through).
fn to_integer_or_infinity(vm: &mut Vm, v: &Value) -> Result<f64, Value> {
    let n = vm.to_number(v)?;
    Ok(if n.is_nan() {
        0.0
    } else if n.is_infinite() {
        n
    } else {
        n.trunc()
    })
}

fn install_number(vm: &mut Vm) {
    let proto = vm.realm.number_proto;
    proto.borrow_mut().internal = Internal::Number(0.0);

    let ctor = vm.new_native_ctor(
        "Number",
        1,
        |vm, _t, args| {
            if args.is_empty() {
                Ok(Value::Number(0.0))
            } else {
                Ok(Value::Number(number_from_value(vm, &arg(args, 0))?))
            }
        },
        |vm, _t, args| {
            let n = if args.is_empty() {
                0.0
            } else {
                number_from_value(vm, &arg(args, 0))?
            };
            Ok(Value::Object(vm.alloc(ObjectData::new(
                Some(vm.realm.number_proto),
                Internal::Number(n),
            ))))
        },
    );
    vm.install_ctor("Number", &ctor, &proto);

    vm.define_constant(&ctor, "MAX_SAFE_INTEGER", Value::Number(9007199254740991.0));
    vm.define_constant(
        &ctor,
        "MIN_SAFE_INTEGER",
        Value::Number(-9007199254740991.0),
    );
    vm.define_constant(&ctor, "MAX_VALUE", Value::Number(f64::MAX));
    vm.define_constant(&ctor, "MIN_VALUE", Value::Number(5e-324));
    vm.define_constant(&ctor, "EPSILON", Value::Number(f64::EPSILON));
    vm.define_constant(&ctor, "POSITIVE_INFINITY", Value::Number(f64::INFINITY));
    vm.define_constant(&ctor, "NEGATIVE_INFINITY", Value::Number(f64::NEG_INFINITY));
    vm.define_constant(&ctor, "NaN", Value::Number(f64::NAN));

    vm.define_method(&ctor, "isInteger", 1, |_vm, _t, args| {
        Ok(Value::Bool(
            matches!(arg(args, 0), Value::Number(n) if n.is_finite() && n.fract() == 0.0),
        ))
    });
    vm.define_method(&ctor, "isSafeInteger", 1, |_vm, _t, args| {
        Ok(Value::Bool(matches!(arg(args, 0), Value::Number(n)
            if n.is_finite() && n.fract() == 0.0 && n.abs() <= 9007199254740991.0)))
    });
    vm.define_method(&ctor, "isFinite", 1, |_vm, _t, args| {
        Ok(Value::Bool(
            matches!(arg(args, 0), Value::Number(n) if n.is_finite()),
        ))
    });
    vm.define_method(&ctor, "isNaN", 1, |_vm, _t, args| {
        Ok(Value::Bool(
            matches!(arg(args, 0), Value::Number(n) if n.is_nan()),
        ))
    });
    // Number.parseInt / Number.parseFloat are the SAME function objects as
    // the globals (spec: "the initial value ... is %parseInt%"). The globals
    // section installs later, so it copies these two onto the global object
    // rather than defining fresh functions.
    vm.define_method(&ctor, "parseFloat", 1, |vm, _t, args| {
        let s = vm.to_js_string(&arg(args, 0))?;
        Ok(Value::Number(super::parse_float(s.as_str())))
    });
    vm.define_method(&ctor, "parseInt", 2, |vm, _t, args| {
        let s = vm.to_js_string(&arg(args, 0))?;
        let radix = {
            let r = arg(args, 1);
            if r.is_undefined() {
                0
            } else {
                vm.to_int32(&r)?
            }
        };
        Ok(Value::Number(super::parse_int(s.as_str(), radix)))
    });

    vm.define_method(&proto, "valueOf", 0, |vm, this, _a| {
        Ok(Value::Number(num_this(vm, &this)?))
    });
    vm.define_method(&proto, "toString", 1, |vm, this, args| {
        let n = num_this(vm, &this)?;
        let r = arg(args, 0);
        // The radix argument is coerced *after* the receiver is validated.
        let radix = if r.is_undefined() {
            10.0
        } else {
            to_integer_or_infinity(vm, &r)?
        };
        if !(2.0..=36.0).contains(&radix) {
            return Err(vm.throw_range("toString() radix must be an integer between 2 and 36"));
        }
        let radix = radix as u32;
        if radix == 10 {
            Ok(Value::str(number_to_string(n)))
        } else {
            Ok(Value::str(number_to_radix(n, radix)))
        }
    });
    vm.define_method(&proto, "toFixed", 1, |vm, this, args| {
        let n = num_this(vm, &this)?;
        let f = to_integer_or_infinity(vm, &arg(args, 0))?;
        if !(0.0..=100.0).contains(&f) {
            return Err(vm.throw_range("toFixed() digits argument must be between 0 and 100"));
        }
        let f = f as usize;
        if n.is_nan() {
            return Ok(Value::str("NaN"));
        }
        if !n.is_finite() {
            return Ok(Value::str(number_to_string(n)));
        }
        if n.abs() >= 1e21 {
            return Ok(Value::str(number_to_string(n)));
        }
        Ok(Value::str(to_fixed_string(n, f)))
    });
}

// ---- additional Number.prototype methods (installed below) ----

fn install_number_extra(vm: &mut Vm) {
    let proto = vm.realm.number_proto;

    // Number.prototype.toLocaleString — without an Intl implementation this is
    // spec-permitted to behave like toString.
    vm.define_method(&proto, "toLocaleString", 0, |vm, this, _args| {
        let n = num_this(vm, &this)?;
        Ok(Value::str(number_to_string(n)))
    });

    // Number.prototype.toExponential(fractionDigits?).
    vm.define_method(&proto, "toExponential", 1, |vm, this, args| {
        let n = num_this(vm, &this)?;
        let f_arg = arg(args, 0);
        // ToIntegerOrInfinity on the argument first (observable side effects),
        // then NaN/Infinity short-circuits per spec ordering.
        let f_undef = f_arg.is_undefined();
        let f = if f_undef {
            0.0
        } else {
            to_integer_or_infinity(vm, &f_arg)?
        };
        if n.is_nan() {
            return Ok(Value::str("NaN"));
        }
        if !n.is_finite() {
            return Ok(Value::str(number_to_string(n)));
        }
        if !f_undef && !(0.0..=100.0).contains(&f) {
            return Err(vm.throw_range("toExponential() argument must be between 0 and 100"));
        }
        Ok(Value::str(to_exponential_string(
            n,
            if f_undef { None } else { Some(f as usize) },
        )))
    });

    // Number.prototype.toPrecision(precision?) — corrected significant-digit
    // formatting. Overrides the earlier (fixed-point) definition because
    // define_method inserts by name into the prototype's property map.
    vm.define_method(&proto, "toPrecision", 1, |vm, this, args| {
        let n = num_this(vm, &this)?;
        let p = arg(args, 0);
        if p.is_undefined() {
            return Ok(Value::str(number_to_string(n)));
        }
        let prec = to_integer_or_infinity(vm, &p)?;
        if n.is_nan() {
            return Ok(Value::str("NaN"));
        }
        if !n.is_finite() {
            return Ok(Value::str(number_to_string(n)));
        }
        if !(1.0..=100.0).contains(&prec) {
            return Err(vm.throw_range("toPrecision() argument must be between 1 and 100"));
        }
        Ok(Value::str(to_precision_string(n, prec as usize)))
    });
}

/// Convert Rust's exponential formatting (`"1.5e2"`, `"1e0"`, `"5e-3"`) into the
/// JavaScript form (`"1.5e+2"`, `"1e+0"`, `"5e-3"`).
fn normalize_exponential(s: &str) -> String {
    if let Some(idx) = s.find(['e', 'E']) {
        let (mantissa, rest) = s.split_at(idx);
        let exp = &rest[1..]; // skip the 'e'/'E'
        let (sign, digits) = if let Some(d) = exp.strip_prefix('-') {
            ('-', d)
        } else if let Some(d) = exp.strip_prefix('+') {
            ('+', d)
        } else {
            ('+', exp)
        };
        format!("{mantissa}e{sign}{digits}")
    } else {
        s.to_string()
    }
}

/// Round a positive value to a string with exactly `f` fractional digits, using
/// round-half-away-from-zero (the spec selects the larger `n` on ties).
fn to_fixed_string(n: f64, f: usize) -> String {
    let neg = n < 0.0;
    let x = n.abs();
    // Produce a decimal string with `f` fractional digits. We round the exact
    // value: format with extra precision then round the decimal manually to
    // avoid Rust's round-half-to-even.
    let body = round_decimal(x, f);
    // A negative value whose rounded magnitude is zero prints without a sign
    // (e.g. `(-0).toFixed(2) === "0.00"`).
    let is_zero = body.bytes().all(|c| c == b'0' || c == b'.');
    if neg && !is_zero {
        format!("-{body}")
    } else {
        body
    }
}

/// Format positive `x` with exactly `frac` digits after the decimal point,
/// rounding half away from zero (the spec selects the larger candidate on ties).
fn round_decimal(x: f64, frac: usize) -> String {
    // Format with extra guard digits so the produced string is the *exact*
    // shortest decimal of the f64 extended with trailing zeros (Rust's float
    // formatter is exact for the full expansion). With the true tail available
    // we can apply round-half-away ourselves without double-rounding through
    // Rust's round-half-to-even at the cut position.
    const GUARD: usize = 25;
    let extra = format!("{x:.*}", frac + GUARD);
    let (int_part, frac_part) = match extra.split_once('.') {
        Some((i, fp)) => (i.to_string(), fp.to_string()),
        None => (extra.clone(), String::new()),
    };
    let int_len = int_part.len();
    let mut digits: Vec<u8> = int_part
        .bytes()
        .chain(frac_part.bytes())
        .map(|b| b - b'0')
        .collect();
    // Position of the first dropped digit (the guard digit).
    let round_pos = int_len + frac;
    let round_up = if round_pos < digits.len() {
        let guard = digits[round_pos];
        if guard > 5 {
            true
        } else if guard < 5 {
            false
        } else {
            // Tie at the guard digit: round away from zero (always up here since
            // we already work with the magnitude). Any nonzero tail also rounds
            // up; an exact .5 rounds up by the spec's "larger candidate" rule.
            true
        }
    } else {
        false
    };
    // Truncate to the kept positions.
    digits.truncate(round_pos);
    if round_up {
        let mut i = digits.len();
        loop {
            if i == 0 {
                digits.insert(0, 1);
                break;
            }
            i -= 1;
            if digits[i] == 9 {
                digits[i] = 0;
            } else {
                digits[i] += 1;
                break;
            }
        }
    }
    // A carry may have grown the integer portion by one digit.
    let new_int_len = digits.len() - frac;
    let int_digits: String = digits[..new_int_len]
        .iter()
        .map(|d| (d + b'0') as char)
        .collect();
    let int_digits = if int_digits.is_empty() {
        "0".to_string()
    } else {
        int_digits
    };
    if frac == 0 {
        int_digits
    } else {
        let frac_digits: String = digits[new_int_len..]
            .iter()
            .map(|d| (d + b'0') as char)
            .collect();
        format!("{int_digits}.{frac_digits}")
    }
}

/// Round `x` (positive, finite) to `sig` significant decimal digits, ties away
/// from zero on the exact binary value — the spec's "if there are two such n,
/// pick the larger n" for toExponential/toPrecision, where Rust's formatter
/// would round ties to even (`(25).toExponential(0)` must be `3e+1`, not
/// `2e+1`). Returns the digit string (length `sig`) and the power-of-ten
/// exponent of its first digit.
fn round_decimal_digits(x: f64, sig: usize) -> (String, i32) {
    debug_assert!(x > 0.0 && x.is_finite() && (1..=101).contains(&sig));
    // 766 fraction digits prints the full exact decimal expansion of any f64
    // (at most 767 significant digits), zero-padded beyond it.
    let exact = format!("{x:.766e}");
    let (mant, exp) = exact.split_once('e').expect("e-format");
    let mut e: i32 = exp.parse().expect("exponent");
    let mut digits: Vec<u8> = mant.bytes().filter(|b| b.is_ascii_digit()).collect();
    let mut carry = digits.get(sig).is_some_and(|&d| d >= b'5');
    digits.truncate(sig);
    let mut i = digits.len();
    while carry && i > 0 {
        i -= 1;
        if digits[i] == b'9' {
            digits[i] = b'0';
        } else {
            digits[i] += 1;
            carry = false;
        }
    }
    if carry {
        // 9.99... rounded up: one more digit ahead, drop the trailing zero.
        digits.insert(0, b'1');
        digits.truncate(sig);
        e += 1;
    }
    while digits.len() < sig {
        digits.push(b'0');
    }
    (String::from_utf8(digits).expect("ascii digits"), e)
}

/// Number::toExponential. `n` is finite. `f` is `Some` for a fixed fraction
/// count, `None` to use as many digits as needed.
fn to_exponential_string(n: f64, f: Option<usize>) -> String {
    if n == 0.0 {
        return match f {
            None | Some(0) => "0e+0".to_string(),
            Some(d) => format!("0.{}e+0", "0".repeat(d)),
        };
    }
    let neg = n < 0.0;
    let x = n.abs();
    let body = match f {
        None => {
            let s = format!("{x:e}");
            normalize_exponential(&s)
        }
        Some(d) => {
            let (digits, e) = round_decimal_digits(x, d + 1);
            let sign = if e >= 0 { '+' } else { '-' };
            if d == 0 {
                format!("{digits}e{sign}{}", e.abs())
            } else {
                format!("{}.{}e{sign}{}", &digits[..1], &digits[1..], e.abs())
            }
        }
    };
    if neg {
        format!("-{body}")
    } else {
        body
    }
}

/// ECMAScript Number::toString-style fixed-precision (significant digits).
/// `prec` is in `[1, 100]`; `n` must be finite.
fn to_precision_string(n: f64, prec: usize) -> String {
    if n == 0.0 {
        return if prec == 1 {
            "0".to_string()
        } else {
            format!("0.{}", "0".repeat(prec - 1))
        };
    }
    let neg = n < 0.0;
    let x = n.abs();
    // Round to `prec` significant digits, spec ties (away from zero).
    let (digits, e) = round_decimal_digits(x, prec);
    let body = if e < -6 || e >= prec as i32 {
        // Exponential form: d1 "." d2..dp "e" sign |e|.
        let mut m = String::new();
        m.push_str(&digits[..1]);
        if prec > 1 {
            m.push('.');
            m.push_str(&digits[1..]);
        }
        let sign = if e >= 0 { '+' } else { '-' };
        format!("{m}e{sign}{}", e.abs())
    } else if e == prec as i32 - 1 {
        // Integer with exactly `prec` digits.
        digits
    } else if e >= 0 {
        // Decimal point after `e + 1` digits.
        let split = (e + 1) as usize;
        format!("{}.{}", &digits[..split], &digits[split..])
    } else {
        // 0. then -(e+1) leading zeros then all `prec` digits.
        let zeros = (-(e + 1)) as usize;
        format!("0.{}{}", "0".repeat(zeros), digits)
    };
    if neg {
        format!("-{body}")
    } else {
        body
    }
}

fn number_to_radix(n: f64, radix: u32) -> String {
    if n.is_nan() {
        return "NaN".into();
    }
    if n == 0.0 {
        return "0".into();
    }
    if n.is_infinite() {
        return if n > 0.0 { "Infinity" } else { "-Infinity" }.into();
    }
    let neg = n < 0.0;
    let x = n.abs();
    let digits = b"0123456789abcdefghijklmnopqrstuvwxyz";

    // Integer part (use f64 arithmetic so we don't truncate huge magnitudes to
    // a u64 incorrectly; build digits from the most-significant end is harder,
    // so accumulate least-significant first then reverse).
    let mut int_val = x.trunc();
    let mut int_str = Vec::new();
    if int_val == 0.0 {
        int_str.push(b'0');
    }
    let r = radix as f64;
    while int_val >= 1.0 {
        let digit = (int_val % r) as usize;
        int_str.push(digits[digit]);
        int_val = (int_val / r).trunc();
    }
    int_str.reverse();
    let mut s = String::from_utf8(int_str).unwrap();

    let mut frac = x.fract();
    if frac > 0.0 {
        s.push('.');
        let mut count = 0;
        // 1100 binary digits is enough to uniquely represent any f64 fraction;
        // cap conservatively to avoid runaway loops on irrational-in-radix
        // fractions while matching typical engine output length.
        while frac > 0.0 && count < 1100 {
            frac *= r;
            let d = frac.trunc() as usize;
            s.push(digits[d.min(35)] as char);
            frac -= d as f64;
            count += 1;
        }
    }
    if neg {
        format!("-{s}")
    } else {
        s
    }
}

fn install_math(vm: &mut Vm) {
    let math = vm.new_object();
    // Math value properties: non-writable, non-enumerable, non-configurable.
    vm.define_constant(&math, "PI", Value::Number(std::f64::consts::PI));
    vm.define_constant(&math, "E", Value::Number(std::f64::consts::E));
    vm.define_constant(&math, "LN2", Value::Number(std::f64::consts::LN_2));
    vm.define_constant(&math, "LN10", Value::Number(std::f64::consts::LN_10));
    vm.define_constant(&math, "LOG2E", Value::Number(std::f64::consts::LOG2_E));
    vm.define_constant(&math, "LOG10E", Value::Number(std::f64::consts::LOG10_E));
    vm.define_constant(&math, "SQRT2", Value::Number(std::f64::consts::SQRT_2));
    vm.define_constant(
        &math,
        "SQRT1_2",
        Value::Number(std::f64::consts::FRAC_1_SQRT_2),
    );

    macro_rules! unary {
        ($name:expr, $f:expr) => {
            vm.define_method(&math, $name, 1, move |vm, _t, args| {
                let n = vm.to_number(&arg(args, 0))?;
                Ok(Value::Number($f(n)))
            });
        };
    }
    unary!("abs", f64::abs);
    unary!("floor", f64::floor);
    unary!("ceil", f64::ceil);
    unary!("round", math_round);
    unary!("trunc", f64::trunc);
    unary!("sign", f64::signum_js);
    unary!("sqrt", f64::sqrt);
    unary!("cbrt", f64::cbrt);
    unary!("exp", f64::exp);
    unary!("expm1", f64::exp_m1);
    unary!("log", math_log);
    unary!("log2", math_log2);
    unary!("log10", math_log10);
    unary!("log1p", math_log1p);
    unary!("sin", f64::sin);
    unary!("cos", f64::cos);
    unary!("tan", f64::tan);
    unary!("asin", f64::asin);
    unary!("acos", f64::acos);
    unary!("atan", f64::atan);
    unary!("sinh", f64::sinh);
    unary!("cosh", f64::cosh);
    unary!("tanh", f64::tanh);
    unary!("asinh", f64::asinh);
    unary!("acosh", f64::acosh);
    unary!("atanh", f64::atanh);
    unary!("fround", |n: f64| {
        if n.is_nan() {
            f64::NAN
        } else {
            n as f32 as f64
        }
    });
    // Math.f16round (ES2025): round to IEEE-754 binary16 and widen back.
    unary!("f16round", |n: f64| {
        if n.is_nan() {
            f64::NAN
        } else {
            super::typedarray::f16_to_f64(super::typedarray::f16_from_f64(n))
        }
    });
    unary!("clz32", |n: f64| {
        let u = crate::vm::to_uint32(n);
        u.leading_zeros() as f64
    });

    // Math.imul(a, b): 32-bit integer multiplication.
    vm.define_method(&math, "imul", 2, |vm, _t, args| {
        let a = vm.to_int32(&arg(args, 0))?;
        let b = vm.to_int32(&arg(args, 1))?;
        Ok(Value::Number(a.wrapping_mul(b) as f64))
    });

    vm.define_method(&math, "pow", 2, |vm, _t, args| {
        let a = vm.to_number(&arg(args, 0))?;
        let b = vm.to_number(&arg(args, 1))?;
        Ok(Value::Number(math_pow(a, b)))
    });
    vm.define_method(&math, "atan2", 2, |vm, _t, args| {
        let a = vm.to_number(&arg(args, 0))?;
        let b = vm.to_number(&arg(args, 1))?;
        Ok(Value::Number(a.atan2(b)))
    });
    vm.define_method(&math, "hypot", 2, |vm, _t, args| {
        // Coerce all arguments first (spec: ToNumber each in order). NaN/Infinity
        // handling: if any is ±Infinity the result is +Infinity (even if another
        // is NaN); otherwise if any is NaN the result is NaN.
        let mut nums = Vec::with_capacity(args.len());
        for a in args {
            nums.push(vm.to_number(a)?);
        }
        if nums.iter().any(|n| n.is_infinite()) {
            return Ok(Value::Number(f64::INFINITY));
        }
        if nums.iter().any(|n| n.is_nan()) {
            return Ok(Value::Number(f64::NAN));
        }
        let mut sum = 0.0_f64;
        for n in nums {
            sum += n * n;
        }
        Ok(Value::Number(sum.sqrt()))
    });
    vm.define_method(&math, "max", 2, |vm, _t, args| {
        // Coerce all first, then reduce.
        let mut nums = Vec::with_capacity(args.len());
        for a in args {
            nums.push(vm.to_number(a)?);
        }
        let mut m = f64::NEG_INFINITY;
        for n in nums {
            if n.is_nan() {
                return Ok(Value::Number(f64::NAN));
            }
            // +0 is considered larger than -0.
            if n > m || (n == 0.0 && m == 0.0 && n.is_sign_positive()) {
                m = n;
            }
        }
        Ok(Value::Number(m))
    });
    vm.define_method(&math, "min", 2, |vm, _t, args| {
        let mut nums = Vec::with_capacity(args.len());
        for a in args {
            nums.push(vm.to_number(a)?);
        }
        let mut m = f64::INFINITY;
        for n in nums {
            if n.is_nan() {
                return Ok(Value::Number(f64::NAN));
            }
            // -0 is considered smaller than +0.
            if n < m || (n == 0.0 && m == 0.0 && n.is_sign_negative()) {
                m = n;
            }
        }
        Ok(Value::Number(m))
    });
    // Math.random is a host effect under replay; here it is deterministic-by-host.
    // Until a host clock/RNG is installed, fall back to a fixed sequence so pure
    // engine tests stay reproducible. The replay layer overrides this.
    vm.define_method(&math, "random", 0, |vm, _t, _a| {
        vm.rng_state = vm
            .rng_state
            .wrapping_mul(6364136223846793005)
            .wrapping_add(1442695040888963407);
        let bits = (vm.rng_state >> 11) as f64;
        Ok(Value::Number(bits / (1u64 << 53) as f64))
    });

    // Math.sumPrecise(iterable) (ES2026 proposal): the exactly-rounded sum of
    // an iterable of Numbers (Shewchuk's non-overlapping partials). The empty
    // sum is -0; any non-Number element is a TypeError that closes the
    // iterator; mixed infinities (or any NaN) give NaN.
    vm.define_method(&math, "sumPrecise", 1, |vm, _t, args| {
        let iterable = arg(args, 0);
        if iterable.is_nullish() {
            return Err(vm.throw_type("Math.sumPrecise requires an iterable"));
        }
        let it = vm.get_iterator(&iterable)?;
        // Exact summation: every finite f64 is an integer multiple of 2^-1074,
        // so accumulate `mantissa << exponent` in a BigInt scaled by 2^-1074
        // (at most ~2100 bits plus log2(count)). Two-sum partial arrays break
        // down when an intermediate sum overflows f64 (e.g. 1e308 + 1e308),
        // where the exact running total exceeds the float range but the final
        // result does not.
        let mut acc = num_bigint::BigInt::from(0u8);
        let mut any_finite_nonzero = false;
        let mut all_minus_zero = true;
        let mut nan = false;
        let mut pos_inf = false;
        let mut neg_inf = false;
        loop {
            let v = match vm.iterator_step(&it)? {
                Some(v) => v,
                None => break,
            };
            let n = match v {
                Value::Number(n) => n,
                _ => {
                    let _ = vm.iterator_close(&it);
                    return Err(vm.throw_type("Math.sumPrecise: every value must be a Number"));
                }
            };
            vm.native_tick()?;
            all_minus_zero = all_minus_zero && n == 0.0 && n.is_sign_negative();
            if n.is_nan() {
                nan = true;
                continue;
            }
            if n == f64::INFINITY {
                pos_inf = true;
                continue;
            }
            if n == f64::NEG_INFINITY {
                neg_inf = true;
                continue;
            }
            if n == 0.0 {
                continue;
            }
            any_finite_nonzero = true;
            let bits = n.to_bits();
            let raw_exp = ((bits >> 52) & 0x7ff) as i64;
            let frac = bits & 0xf_ffff_ffff_ffff;
            // Value = mantissa * 2^shift * 2^-1074 with integer shift >= 0.
            let (mantissa, shift) = if raw_exp == 0 {
                (frac, 0u32) // subnormal: frac * 2^-1074
            } else {
                (frac | (1 << 52), (raw_exp - 1) as u32)
            };
            let mut term = num_bigint::BigInt::from(mantissa) << shift;
            if n < 0.0 {
                term = -term;
            }
            acc += term;
        }
        if nan || (pos_inf && neg_inf) {
            return Ok(Value::Number(f64::NAN));
        }
        if pos_inf {
            return Ok(Value::Number(f64::INFINITY));
        }
        if neg_inf {
            return Ok(Value::Number(f64::NEG_INFINITY));
        }
        if !any_finite_nonzero {
            return Ok(Value::Number(if all_minus_zero { -0.0 } else { 0.0 }));
        }
        Ok(Value::Number(round_scaled_bigint(&acc)))
    });

    // Math[Symbol.toStringTag] = "Math" (non-writable, non-enumerable, configurable).
    let tag = vm.realm.symbol_to_string_tag.clone();
    math.borrow_mut().own_insert(
        PropertyKey::Sym(tag),
        Property {
            kind: PropertyKind::Data {
                value: Value::str("Math"),
            },
            writable: false,
            enumerable: false,
            configurable: true,
        },
    );

    // Register the canonical Math object and the kernel-supported methods so
    // the typed loop kernels (`kernel.rs`) can identity-check them at entry:
    // a kernel using `Math.max` runs only while the global `Math` binding and
    // the method are still these exact objects (methods are writable).
    vm.realm.math_object = Some(math);
    vm.realm.math_kernel = crate::bytecode::KMath::ALL
        .iter()
        .map(|k| {
            match math
                .borrow()
                .own_get(&PropertyKey::str(k.name()))
                .and_then(|p| p.value().cloned())
            {
                Some(Value::Object(o)) => o,
                _ => unreachable!("Math.{} installed above", k.name()),
            }
        })
        .collect();
    vm.define_value(&vm.realm.global.clone(), "Math", Value::Object(math));
}

/// Math.round: round half toward +Infinity, preserving the sign of zero and the
/// edge case where the result is in `(-1, -0]` (e.g. `round(-0.5) === -0`).
/// The 2-argument folds of `Math.max`/`Math.min` — EXACTLY the builtin
/// closures' logic over two elements, shared with the typed loop kernels so
/// kernel results are bit-identical (NaN poisoning, +0 beats -0, etc.).
pub(crate) fn math_max2(a: f64, b: f64) -> f64 {
    let mut m = f64::NEG_INFINITY;
    for n in [a, b] {
        if n.is_nan() {
            return f64::NAN;
        }
        if n > m || (n == 0.0 && m == 0.0 && n.is_sign_positive()) {
            m = n;
        }
    }
    m
}

pub(crate) fn math_min2(a: f64, b: f64) -> f64 {
    let mut m = f64::INFINITY;
    for n in [a, b] {
        if n.is_nan() {
            return f64::NAN;
        }
        if n < m || (n == 0.0 && m == 0.0 && n.is_sign_negative()) {
            m = n;
        }
    }
    m
}

pub(crate) fn math_imul2(a: f64, b: f64) -> f64 {
    crate::vm::to_int32(a).wrapping_mul(crate::vm::to_int32(b)) as f64
}

pub(crate) fn math_sign(n: f64) -> f64 {
    f64::signum_js(n)
}

pub(crate) fn math_fround(n: f64) -> f64 {
    if n.is_nan() {
        f64::NAN
    } else {
        n as f32 as f64
    }
}

pub(crate) fn math_round(n: f64) -> f64 {
    if n.is_nan() || n.is_infinite() || n == 0.0 {
        return n;
    }
    // At or beyond 2^52 every f64 is already an integer, and `n + 0.5` would
    // round (e.g. -(2^53 - 1) + 0.5 lands on the even neighbor). Return as-is.
    if n.abs() >= 4_503_599_627_370_496.0 {
        return n;
    }
    // `n - floor(n)` is exact, so comparing the fraction against 0.5 avoids
    // the double-rounding of `(n + 0.5).floor()` (0.49999999999999994 + 0.5
    // ties up to 1.0).
    let f = n.floor();
    let r = if n - f >= 0.5 { f + 1.0 } else { f };
    if r == 0.0 && n < 0.0 {
        -0.0 // keep the sign: Math.round(-0.3) is -0
    } else {
        r
    }
}

/// Round an exact integer in units of 2^-1074 (the scale Math.sumPrecise
/// accumulates at — every finite f64 is such a multiple) to the nearest f64,
/// ties to even, overflowing to ±Infinity.
fn round_scaled_bigint(acc: &num_bigint::BigInt) -> f64 {
    use num_bigint::{BigUint, Sign};
    use num_traits::ToPrimitive;
    // 2^e for a normal-range exponent, built from the IEEE bit pattern.
    fn pow2(e: i64) -> f64 {
        debug_assert!((-1022..=1023).contains(&e));
        f64::from_bits(((e + 1023) as u64) << 52)
    }
    // m (an exact <= 53-bit integer) * 2^e, split so each step stays exact.
    fn ldexp53(m: u64, e: i64) -> f64 {
        let e1 = e / 2;
        let e2 = e - e1;
        (m as f64) * pow2(e1) * pow2(e2)
    }
    let neg = acc.sign() == Sign::Minus;
    let mag = acc.magnitude();
    let bits = mag.bits();
    let v = if bits == 0 {
        // Exact cancellation of nonzero addends sums to +0.
        return 0.0;
    } else if bits <= 53 {
        // Fits the mantissa exactly (subnormal or small normal).
        ldexp53(mag.to_u64().expect("<= 53 bits"), -1074)
    } else {
        // Keep the top 53 bits; the remainder below decides the rounding.
        let s = bits - 53;
        let top: BigUint = mag >> s;
        let mut m = top.to_u64().expect("53 bits");
        let rem = mag - (top << s);
        let halfway: BigUint = BigUint::from(1u8) << (s - 1);
        if rem > halfway || (rem == halfway && (m & 1) == 1) {
            m += 1;
        }
        let mut s = s as i64;
        if m == 1 << 53 {
            m = 1 << 52;
            s += 1;
        }
        // Value = m * 2^(s - 1074) with m in [2^52, 2^53): the leading bit
        // sits at 2^(52 + s - 1074), past which f64 overflows.
        let e = s - 1074;
        if 52 + e > 1023 {
            f64::INFINITY
        } else {
            ldexp53(m, e)
        }
    };
    if neg {
        -v
    } else {
        v
    }
}

/// Math.pow with ECMAScript exponentiation special cases that `f64::powf` does
/// not match (notably `pow(1, ±Inf)` and `pow(±1, NaN)` -> NaN).
pub(crate) fn math_pow(base: f64, exp: f64) -> f64 {
    if exp.is_nan() {
        return f64::NAN;
    }
    if exp == 0.0 {
        // pow(x, ±0) is 1 even when x is NaN.
        return 1.0;
    }
    if base.is_nan() {
        return f64::NAN;
    }
    if exp.is_infinite() {
        let ab = base.abs();
        if ab == 1.0 {
            // pow(±1, ±Inf) is NaN.
            return f64::NAN;
        }
        if ab > 1.0 {
            return if exp > 0.0 { f64::INFINITY } else { 0.0 };
        } else {
            return if exp > 0.0 { 0.0 } else { f64::INFINITY };
        }
    }
    base.powf(exp)
}

/// Math.log family: return NaN for arguments outside the real domain rather than
/// relying on platform-specific behavior.
fn math_log(n: f64) -> f64 {
    if n < 0.0 {
        f64::NAN
    } else {
        n.ln()
    }
}
fn math_log2(n: f64) -> f64 {
    if n < 0.0 {
        f64::NAN
    } else {
        n.log2()
    }
}
fn math_log10(n: f64) -> f64 {
    if n < 0.0 {
        f64::NAN
    } else {
        n.log10()
    }
}
fn math_log1p(n: f64) -> f64 {
    if n < -1.0 {
        f64::NAN
    } else {
        n.ln_1p()
    }
}

trait SignumJs {
    fn signum_js(self) -> f64;
}
impl SignumJs for f64 {
    fn signum_js(self) -> f64 {
        if self.is_nan() {
            f64::NAN
        } else if self == 0.0 {
            self // preserves -0/+0
        } else if self > 0.0 {
            1.0
        } else {
            -1.0
        }
    }
}

// ---- JSON ----

fn install_json(vm: &mut Vm) {
    let json = vm.new_object();
    vm.define_method(&json, "parse", 2, |vm, _t, args| {
        let s = vm.to_js_string(&arg(args, 0))?;
        let mut p = JsonParser {
            bytes: s.as_str().as_bytes(),
            pos: 0,
            src: s.as_str(),
            shape_paths: Vec::new(),
            depth: 0,
        };
        p.skip_ws();
        let v = p.parse_value(vm)?;
        p.skip_ws();
        if p.pos != p.bytes.len() {
            return Err(vm.throw_syntax("Unexpected non-whitespace character after JSON"));
        }
        // reviver
        let reviver = arg(args, 1);
        if vm.is_callable(&reviver) {
            let holder = vm.new_object();
            holder
                .borrow_mut()
                .own_insert(PropertyKey::str(""), Property::data(v));
            return json_revive(vm, &holder, "", &reviver);
        }
        Ok(v)
    });
    vm.define_method(&json, "stringify", 3, |vm, _t, args| {
        let value = arg(args, 0);
        let replacer = arg(args, 1);
        // Build the property allowlist (array replacer) and capture the function
        // replacer if present.
        let (rep_fn, rep_list) = json_build_replacer(vm, &replacer)?;
        let indent = json_indent(vm, &arg(args, 2))?;
        let mut state = StringifyState {
            indent,
            rep_fn,
            rep_list,
            seen: Vec::new(),
        };
        // Wrap with a holder whose "" key is the value, and invoke from there so
        // a top-level toJSON / replacer call sees key "".
        let holder = vm.new_object();
        holder
            .borrow_mut()
            .own_insert(PropertyKey::str(""), Property::data(value));
        let mut out = Vec::with_capacity(128);
        let root_key = JsString::from("");
        if json_stringify(
            vm,
            &Value::Object(holder),
            &root_key,
            "",
            &mut state,
            &mut out,
        )? {
            // One shared byte buffer for the whole tree; every write above is
            // either a well-formed-string slice or ASCII punctuation, so this
            // single end-of-serialize validation cannot fail.
            Ok(Value::str(
                String::from_utf8(out).expect("JSON output is UTF-8"),
            ))
        } else {
            Ok(Value::Undefined)
        }
    });
    // JSON[Symbol.toStringTag] = "JSON" (non-writable, non-enumerable, configurable).
    let tag = vm.realm.symbol_to_string_tag.clone();
    json.borrow_mut().own_insert(
        PropertyKey::Sym(tag),
        Property {
            kind: PropertyKind::Data {
                value: Value::str("JSON"),
            },
            writable: false,
            enumerable: false,
            configurable: true,
        },
    );
    vm.define_value(&vm.realm.global.clone(), "JSON", Value::Object(json));
}

struct StringifyState {
    indent: String,
    rep_fn: Option<Value>,
    rep_list: Option<Vec<JsString>>,
    seen: Vec<usize>,
}

/// Resolve the replacer argument into an optional function and an optional
/// property allowlist (deduplicated, in order).
fn json_build_replacer(
    vm: &mut Vm,
    replacer: &Value,
) -> Result<(Option<Value>, Option<Vec<JsString>>), Value> {
    if vm.is_callable(replacer) {
        return Ok((Some(replacer.clone()), None));
    }
    if let Value::Object(o) = replacer {
        // IsArray pierces proxies (a revoked proxy throws); a proxy array
        // replacer reads its length and elements through [[Get]] traps.
        let is_array = crate::builtins::fundamental::is_array_exotic(vm, o)?;
        if is_array {
            let len_v = vm.get_prop(replacer, &PropertyKey::str("length"))?;
            let len = vm.to_length(&len_v)?;
            let mut list: Vec<JsString> = Vec::new();
            for i in 0..len {
                let el = vm.get_prop(replacer, &PropertyKey::from_index(i as u32))?;
                // A property name is added for String/Number entries (and the
                // boxed forms thereof).
                let name = match &el {
                    Value::String(s) => Some(s.clone()),
                    Value::Number(n) => Some(JsString::from(number_to_string(*n))),
                    Value::Object(obj) => {
                        let cls = obj.borrow().class_name();
                        if cls == "String" || cls == "Number" {
                            Some(vm.to_js_string(&el)?)
                        } else {
                            None
                        }
                    }
                    _ => None,
                };
                if let Some(name) = name {
                    if !list.contains(&name) {
                        list.push(name);
                    }
                }
            }
            return Ok((None, Some(list)));
        }
    }
    Ok((None, None))
}

fn json_indent(vm: &mut Vm, v: &Value) -> Result<String, Value> {
    // A boxed Number/String replacer-space unwraps to its primitive.
    let v = if let Value::Object(o) = v {
        let cls = o.borrow().class_name();
        match cls {
            "Number" => Value::Number(vm.to_number(v)?),
            "String" => Value::String(vm.to_js_string(v)?),
            _ => v.clone(),
        }
    } else {
        v.clone()
    };
    Ok(match &v {
        Value::Number(n) => {
            let count = (*n as i64).clamp(0, 10).max(0) as usize;
            " ".repeat(count)
        }
        Value::String(s) => s.as_str().chars().take(10).collect(),
        _ => String::new(),
    })
}

/// Spec `InternalizeJSONProperty`: walk via Get / [[Delete]] /
/// CreateDataProperty — proxy traps fire and their abrupt completions
/// propagate; a CreateDataProperty/Delete that merely FAILS is ignored.
fn json_revive(vm: &mut Vm, holder: &JsObject, key: &str, reviver: &Value) -> Result<Value, Value> {
    let val = vm.get_prop(&Value::Object(*holder), &PropertyKey::str(key))?;
    if let Value::Object(o) = &val {
        // IsArray pierces proxies (a revoked proxy is a TypeError).
        let is_array = super::fundamental::is_array_exotic(vm, o)?;
        if is_array {
            let len_v = vm.get_prop(&val, &PropertyKey::str("length"))?;
            let len = vm.to_length(&len_v)?;
            for i in 0..len {
                let k = i.to_string();
                let pk = PropertyKey::str(&k);
                let new = json_revive(vm, o, &k, reviver)?;
                if new.is_undefined() {
                    vm.delete_prop(&val, &pk)?;
                } else {
                    json_create_data(vm, o, &pk, new)?;
                }
            }
        } else {
            // EnumerableOwnPropertyNames: the proxy ownKeys /
            // getOwnPropertyDescriptor traps are consulted (and may throw).
            let keys: Vec<JsString> = if vm.is_proxy(o) {
                let mut out = Vec::new();
                for k in vm.own_property_keys(o)? {
                    if let PropertyKey::Str(s) = k {
                        let pk = PropertyKey::Str(s.clone());
                        let desc = vm.proxy_get_own_descriptor(o, &pk)?;
                        if matches!(&desc, Value::Object(_)) {
                            let e = vm.get_prop(&desc, &PropertyKey::str("enumerable"))?;
                            if vm.to_boolean(&e) {
                                out.push(s);
                            }
                        }
                    }
                }
                out
            } else {
                vm.enumerable_own_string_keys(o)
            };
            for k in keys {
                let pk = PropertyKey::Str(k.clone());
                let new = json_revive(vm, o, k.as_str(), reviver)?;
                if new.is_undefined() {
                    vm.delete_prop(&val, &pk)?;
                } else {
                    json_create_data(vm, o, &pk, new)?;
                }
            }
        }
    }
    vm.call(
        reviver.clone(),
        Value::Object(*holder),
        &[Value::str(key), val],
    )
}

/// `CreateDataProperty(o, key, v)` for the reviver walk: a definition that
/// returns false is ignored; an abrupt completion propagates.
fn json_create_data(vm: &mut Vm, o: &JsObject, key: &PropertyKey, v: Value) -> Result<(), Value> {
    let desc = vm.new_object();
    let dv = Value::Object(desc);
    vm.set_prop(&dv, &PropertyKey::str("value"), v)?;
    for f in ["writable", "enumerable", "configurable"] {
        vm.set_prop(&dv, &PropertyKey::str(f), Value::Bool(true))?;
    }
    if vm.is_proxy(o) {
        let _ = vm.proxy_define_property(o, key, dv)?;
    } else {
        let d = super::fundamental::to_property_descriptor(vm, &dv)?;
        let _ = super::fundamental::define_own_property(vm, o, key, &d, false)?;
    }
    Ok(())
}

struct JsonParser<'a> {
    bytes: &'a [u8],
    pos: usize,
    src: &'a str,
    /// Record-shape cursor (docs/js-object-shapes-design.md §3.3): per
    /// object-nesting depth, the shape chain (first key → leaf) of the last
    /// COMPLETED object at that depth. The dominant JSON input — an array of
    /// same-structure records — makes every record after the first advance
    /// this path with one parent-pointer + key compare per key (interned
    /// keys hit the `Rc` fast path), skipping the transition-table hash;
    /// the object is then one slot-vec allocation. Depth-indexed so nested
    /// records don't clobber their parent's cursor mid-object.
    shape_paths: Vec<Vec<std::rc::Rc<crate::shape::Shape>>>,
    depth: usize,
}

impl<'a> JsonParser<'a> {
    fn skip_ws(&mut self) {
        while self.pos < self.bytes.len() {
            match self.bytes[self.pos] {
                b' ' | b'\t' | b'\n' | b'\r' => self.pos += 1,
                _ => break,
            }
        }
    }
    fn parse_value(&mut self, vm: &mut Vm) -> Result<Value, Value> {
        self.skip_ws();
        if self.pos >= self.bytes.len() {
            return Err(vm.throw_syntax("Unexpected end of JSON input"));
        }
        match self.bytes[self.pos] {
            b'{' => self.parse_object(vm),
            b'[' => self.parse_array(vm),
            b'"' => Ok(Value::String(self.parse_string(vm)?)),
            b't' => self.parse_lit(vm, "true", Value::Bool(true)),
            b'f' => self.parse_lit(vm, "false", Value::Bool(false)),
            b'n' => self.parse_lit(vm, "null", Value::Null),
            b'-' | b'0'..=b'9' => self.parse_number(vm),
            _ => Err(vm.throw_syntax("Unexpected token in JSON")),
        }
    }
    fn parse_lit(&mut self, vm: &mut Vm, lit: &str, val: Value) -> Result<Value, Value> {
        if self.src[self.pos..].starts_with(lit) {
            self.pos += lit.len();
            Ok(val)
        } else {
            Err(vm.throw_syntax("Unexpected token in JSON"))
        }
    }
    fn parse_number(&mut self, vm: &mut Vm) -> Result<Value, Value> {
        // Validate the JSON number grammar strictly:
        //   -? (0 | [1-9][0-9]*) ( . [0-9]+ )? ( [eE] [+-]? [0-9]+ )?
        let start = self.pos;
        let b = self.bytes;
        let mut i = self.pos;
        let n = b.len();
        if i < n && b[i] == b'-' {
            i += 1;
        }
        // Integer part.
        if i < n && b[i] == b'0' {
            i += 1;
        } else if i < n && (b'1'..=b'9').contains(&b[i]) {
            i += 1;
            while i < n && b[i].is_ascii_digit() {
                i += 1;
            }
        } else {
            return Err(vm.throw_syntax("Invalid number in JSON"));
        }
        // Fraction.
        if i < n && b[i] == b'.' {
            i += 1;
            if i >= n || !b[i].is_ascii_digit() {
                return Err(vm.throw_syntax("Invalid number in JSON"));
            }
            while i < n && b[i].is_ascii_digit() {
                i += 1;
            }
        }
        // Exponent.
        if i < n && (b[i] == b'e' || b[i] == b'E') {
            i += 1;
            if i < n && (b[i] == b'+' || b[i] == b'-') {
                i += 1;
            }
            if i >= n || !b[i].is_ascii_digit() {
                return Err(vm.throw_syntax("Invalid number in JSON"));
            }
            while i < n && b[i].is_ascii_digit() {
                i += 1;
            }
        }
        self.pos = i;
        // Small pure-integer literals — the dominant JSON number shape —
        // convert exactly by accumulation (≤ 15 digits < 2^53), skipping the
        // general dec2flt machinery.
        let digits = &b[start..i];
        let (neg, digs) = match digits.split_first() {
            Some((b'-', rest)) => (true, rest),
            _ => (false, digits),
        };
        if !digs.is_empty() && digs.len() <= 15 && digs.iter().all(|c| c.is_ascii_digit()) {
            let mut v: i64 = 0;
            for &c in digs {
                v = v * 10 + i64::from(c - b'0');
            }
            let f = if neg { -(v as f64) } else { v as f64 };
            return Ok(Value::Number(f));
        }
        self.src[start..i]
            .parse::<f64>()
            .map(Value::Number)
            .map_err(|_| vm.throw_syntax("Invalid number in JSON"))
    }
    fn parse_string(&mut self, vm: &mut Vm) -> Result<JsString, Value> {
        self.pos += 1; // opening quote
                       // Fast path: a string with no escapes and no control characters —
                       // the overwhelmingly common case — is ONE slice copy instead of
                       // per-char pushes. (Multi-byte UTF-8 passes through: continuation
                       // bytes are ≥ 0x80 and match none of the terminators.)
        let start = self.pos;
        let mut i = self.pos;
        while i < self.bytes.len() {
            match self.bytes[i] {
                b'"' => {
                    self.pos = i + 1;
                    // One allocation: straight from the source slice into the
                    // Rc backing (the old String round-trip copied twice).
                    return Ok(JsString::new(&self.src[start..i]));
                }
                b'\\' | 0x00..=0x1f => break,
                _ => i += 1,
            }
        }
        // Slow path: seed with the clean prefix, continue escape-aware.
        let mut s = String::with_capacity((i - start) + 16);
        s.push_str(&self.src[start..i]);
        self.pos = i;
        while self.pos < self.bytes.len() {
            let c = self.bytes[self.pos];
            match c {
                b'"' => {
                    self.pos += 1;
                    return Ok(JsString::from(s));
                }
                b'\\' => {
                    self.pos += 1;
                    if self.pos >= self.bytes.len() {
                        break;
                    }
                    match self.bytes[self.pos] {
                        b'"' => s.push('"'),
                        b'\\' => s.push('\\'),
                        b'/' => s.push('/'),
                        b'b' => s.push('\u{08}'),
                        b'f' => s.push('\u{0c}'),
                        b'n' => s.push('\n'),
                        b'r' => s.push('\r'),
                        b't' => s.push('\t'),
                        b'u' => {
                            let code = self.parse_hex4(vm)?;
                            // Handle surrogate pairs.
                            if (0xD800..=0xDBFF).contains(&code) {
                                // High surrogate: look for a following low surrogate.
                                if self.pos + 2 < self.bytes.len()
                                    && self.bytes[self.pos + 1] == b'\\'
                                    && self.bytes[self.pos + 2] == b'u'
                                {
                                    let save = self.pos;
                                    self.pos += 2; // consume "\u"
                                    let low = self.parse_hex4(vm)?;
                                    if (0xDC00..=0xDFFF).contains(&low) {
                                        let combined =
                                            0x10000 + ((code - 0xD800) << 10) + (low - 0xDC00);
                                        s.push(char::from_u32(combined).unwrap_or('\u{fffd}'));
                                    } else {
                                        // Not a low surrogate: emit replacement for the
                                        // lone high surrogate and reparse from `save`.
                                        s.push('\u{fffd}');
                                        self.pos = save;
                                    }
                                } else {
                                    s.push('\u{fffd}');
                                }
                            } else if (0xDC00..=0xDFFF).contains(&code) {
                                // Lone low surrogate.
                                s.push('\u{fffd}');
                            } else {
                                s.push(char::from_u32(code).unwrap_or('\u{fffd}'));
                            }
                        }
                        _ => return Err(vm.throw_syntax("Invalid escape in JSON")),
                    }
                    self.pos += 1;
                }
                0x00..=0x1f => {
                    // Control characters must be escaped in JSON strings.
                    return Err(vm.throw_syntax("Bad control character in JSON string"));
                }
                _ => {
                    // Multi-byte safe: copy the char.
                    let ch = self.src[self.pos..].chars().next().unwrap();
                    s.push(ch);
                    self.pos += ch.len_utf8();
                }
            }
        }
        Err(vm.throw_syntax("Unterminated string in JSON"))
    }
    /// Reads the 4 hex digits following a `\u` (with `self.pos` on the `u`).
    /// Leaves `self.pos` on the last hex digit.
    fn parse_hex4(&mut self, vm: &mut Vm) -> Result<u32, Value> {
        if self.pos + 4 >= self.bytes.len() {
            return Err(vm.throw_syntax("Invalid unicode escape in JSON"));
        }
        let hex = &self.src[self.pos + 1..self.pos + 5];
        let code = u32::from_str_radix(hex, 16)
            .map_err(|_| vm.throw_syntax("Invalid unicode escape in JSON"))?;
        self.pos += 4;
        Ok(code)
    }
    fn parse_array(&mut self, vm: &mut Vm) -> Result<Value, Value> {
        self.pos += 1;
        let mut elems = Vec::new();
        self.skip_ws();
        if self.pos < self.bytes.len() && self.bytes[self.pos] == b']' {
            self.pos += 1;
            return Ok(Value::Object(vm.new_array(elems)));
        }
        loop {
            let v = self.parse_value(vm)?;
            elems.push(v);
            self.skip_ws();
            if self.pos >= self.bytes.len() {
                return Err(vm.throw_syntax("Unexpected end of JSON input"));
            }
            match self.bytes[self.pos] {
                b',' => {
                    self.pos += 1;
                }
                b']' => {
                    self.pos += 1;
                    break;
                }
                _ => return Err(vm.throw_syntax("Expected ',' or ']' in JSON array")),
            }
        }
        Ok(Value::Object(vm.new_array(elems)))
    }
    /// An object key: the unescaped fast path is interned by source slice
    /// (see the `keys` field) and, across parses, through the Vm-level
    /// `json_keys` cache (same-shaped documents parsed repeatedly reuse one
    /// `Rc<str>` per distinct key — the poll/roundtrip pattern); anything
    /// needing escape processing falls back to the general string parser.
    /// `self.pos` is on the opening quote.
    fn parse_key(&mut self, vm: &mut Vm) -> Result<PropertyKey, Value> {
        let start = self.pos + 1;
        let mut i = start;
        while i < self.bytes.len() {
            match self.bytes[i] {
                b'"' => {
                    let s = &self.src[start..i];
                    self.pos = i + 1;
                    // The cross-parse cache alone: a borrowed-`&str` probe is
                    // one hash either way, and a per-parse side table costs
                    // more to build than it saves (its rehash showed up in
                    // round-trip profiles).
                    let k = if let Some(k) = vm.json_keys.get(s) {
                        k.clone()
                    } else {
                        let k = PropertyKey::str(s);
                        // Bounded: a pathological stream of distinct keys
                        // resets the cache rather than growing it.
                        if vm.json_keys.len() >= 4096 {
                            vm.json_keys.clear();
                        }
                        vm.json_keys.insert(s.into(), k.clone());
                        k
                    };
                    return Ok(k);
                }
                b'\\' | 0x00..=0x1f => break,
                _ => i += 1,
            }
        }
        Ok(PropertyKey::Str(self.parse_string(vm)?))
    }

    fn parse_object(&mut self, vm: &mut Vm) -> Result<Value, Value> {
        self.pos += 1;
        self.skip_ws();
        if self.pos < self.bytes.len() && self.bytes[self.pos] == b'}' {
            self.pos += 1;
            return Ok(Value::Object(vm.new_object()));
        }
        self.depth += 1;
        if self.shape_paths.len() < self.depth {
            self.shape_paths.push(Vec::new());
        }
        let r = self.parse_object_members(vm);
        self.depth -= 1;
        r
    }

    /// The member loop of a NON-EMPTY object, accumulated locally: keys and
    /// values build a (shape, slots) pair directly — the object materializes
    /// with ONE allocation (the slot vec) at the closing brace. The
    /// record-shape cursor (`shape_paths`, see the field docs) makes a
    /// repeat of the previous record's key sequence advance by pointer
    /// compares alone; a divergent key falls back to the memoized
    /// transition tree, and duplicate/index-spam keys take the same
    /// replace/demote edges as `ObjectData::own_insert`.
    fn parse_object_members(&mut self, vm: &mut Vm) -> Result<Value, Value> {
        let mut shape = vm.realm.shape_root.clone();
        let mut slots: Vec<PropertyKind> = Vec::with_capacity(8);
        let mut dict: Option<crate::fxhash::FxIndexMap<PropertyKey, Property>> = None;
        let mut on_path = true;
        let mut has_idx_keys = false;
        loop {
            self.skip_ws();
            if self.pos >= self.bytes.len() || self.bytes[self.pos] != b'"' {
                return Err(vm.throw_syntax("Expected string key in JSON object"));
            }
            let key = self.parse_key(vm)?;
            self.skip_ws();
            if self.pos >= self.bytes.len() || self.bytes[self.pos] != b':' {
                return Err(vm.throw_syntax("Expected ':' in JSON object"));
            }
            self.pos += 1;
            has_idx_keys |= key.array_index().is_some();
            let v = self.parse_value(vm)?;
            let prop = PropertyKind::Data { value: v };
            if let Some(map) = &mut dict {
                map.insert(key, Property::from_parts(prop, crate::shape::ATTR_DEFAULT));
            } else {
                let cursor_hit = on_path
                    .then(|| self.shape_paths[self.depth - 1].get(slots.len()))
                    .flatten()
                    .filter(|next| next.appends(&shape, &key))
                    .cloned();
                if let Some(next) = cursor_hit {
                    shape = next;
                    slots.push(prop);
                } else if let Some(slot) = shape.lookup(&key) {
                    // Duplicate key: last value wins, first position kept
                    // (CreateDataProperty on an existing key).
                    slots[slot as usize] = prop;
                } else if crate::shape::Shape::can_append(&key, slots.len()) {
                    on_path = false;
                    shape = shape.transition(key);
                    slots.push(prop);
                } else {
                    // Integer-key spam: same demotion edge as own_insert.
                    on_path = false;
                    let mut map = crate::fxhash::FxIndexMap::with_capacity_and_hasher(
                        slots.len() + 1,
                        Default::default(),
                    );
                    for (k, p) in shape.keys_in_order().into_iter().zip(slots.drain(..)) {
                        map.insert(
                            k.clone(),
                            Property::from_parts(p, crate::shape::ATTR_DEFAULT),
                        );
                    }
                    map.insert(key, Property::from_parts(prop, crate::shape::ATTR_DEFAULT));
                    dict = Some(map);
                }
            }
            self.skip_ws();
            if self.pos >= self.bytes.len() {
                return Err(vm.throw_syntax("Unexpected end of JSON input"));
            }
            match self.bytes[self.pos] {
                b',' => self.pos += 1,
                b'}' => {
                    self.pos += 1;
                    break;
                }
                _ => return Err(vm.throw_syntax("Expected ',' or '}' in JSON object")),
            }
        }
        let proto = Some(vm.realm.object_proto);
        let obj = match dict {
            Some(map) => {
                let mut data = ObjectData::new(proto, Internal::Ordinary);
                data.set_props_map(map);
                vm.alloc(data)
            }
            None => {
                if !on_path {
                    // Remember this record's chain for its siblings.
                    self.shape_paths[self.depth - 1] = shape.path_from_root();
                }
                vm.alloc(ObjectData::new_shaped_with(
                    proto,
                    shape,
                    slots,
                    has_idx_keys,
                ))
            }
        };
        Ok(Value::Object(obj))
    }
}

/// QuoteJSONString, appended to `out`. Only `"`, `\` and control characters
/// need escaping — all single ASCII bytes — so the scan copies maximal
/// clean RUNS (multi-byte UTF-8 included wholesale; every continuation byte
/// is ≥ 0x80 and never matches) instead of pushing char by char.
fn json_quote_into(s: &JsString, out: &mut Vec<u8>) {
    const HEX: &[u8; 16] = b"0123456789abcdef";
    if !s.is_well_formed() {
        // Unpaired surrogates cannot appear in JSON text: well-formed
        // JSON.stringify escapes each as `\udXXX` (a code-unit walk — the
        // lossy &str view would emit U+FFFD instead).
        out.push(b'"');
        let units = s.to_utf16_vec();
        let mut i = 0usize;
        while i < units.len() {
            let u = units[i];
            i += 1;
            match u {
                0xd800..=0xdbff if i < units.len() && (0xdc00..=0xdfff).contains(&units[i]) => {
                    // A proper pair: emit the astral character itself.
                    let lo = units[i];
                    i += 1;
                    let cp = 0x10000 + (((u as u32) - 0xd800) << 10) + ((lo as u32) - 0xdc00);
                    let c = char::from_u32(cp).expect("astral code point");
                    let mut buf = [0u8; 4];
                    out.extend_from_slice(c.encode_utf8(&mut buf).as_bytes());
                }
                0xd800..=0xdfff => {
                    out.extend_from_slice(b"\\u");
                    for shift in [12, 8, 4, 0] {
                        out.push(HEX[((u >> shift) & 0xf) as usize]);
                    }
                }
                _ => {
                    let c = char::from_u32(u as u32).expect("non-surrogate BMP unit");
                    match c {
                        '"' => out.extend_from_slice(b"\\\""),
                        '\\' => out.extend_from_slice(b"\\\\"),
                        '\n' => out.extend_from_slice(b"\\n"),
                        '\r' => out.extend_from_slice(b"\\r"),
                        '\t' => out.extend_from_slice(b"\\t"),
                        '\u{8}' => out.extend_from_slice(b"\\b"),
                        '\u{c}' => out.extend_from_slice(b"\\f"),
                        c if (c as u32) < 0x20 => {
                            out.extend_from_slice(b"\\u00");
                            out.push(HEX[(c as usize) >> 4]);
                            out.push(HEX[(c as usize) & 0xf]);
                        }
                        c => {
                            let mut buf = [0u8; 4];
                            out.extend_from_slice(c.encode_utf8(&mut buf).as_bytes());
                        }
                    }
                }
            }
        }
        out.push(b'"');
        return;
    }
    out.push(b'"');
    // Well-formed strings (the inline/heap/rope arms) quote straight from
    // their raw UTF-8 bytes — no re-validation.
    let bytes: &[u8] = s.wtf8_bytes();
    let mut run = 0usize;
    for (i, &c) in bytes.iter().enumerate() {
        if c == b'"' || c == b'\\' || c < 0x20 {
            out.extend_from_slice(&bytes[run..i]);
            match c {
                b'"' => out.extend_from_slice(b"\\\""),
                b'\\' => out.extend_from_slice(b"\\\\"),
                b'\n' => out.extend_from_slice(b"\\n"),
                b'\r' => out.extend_from_slice(b"\\r"),
                b'\t' => out.extend_from_slice(b"\\t"),
                0x08 => out.extend_from_slice(b"\\b"),
                0x0c => out.extend_from_slice(b"\\f"),
                c => {
                    const HEX: &[u8; 16] = b"0123456789abcdef";
                    out.extend_from_slice(b"\\u00");
                    out.push(HEX[(c >> 4) as usize]);
                    out.push(HEX[(c & 0xf) as usize]);
                }
            }
            run = i + 1;
        }
    }
    out.extend_from_slice(&bytes[run..]);
    out.push(b'"');
}

/// SerializeJSONProperty: stringify `holder[key]` APPENDED to `out`,
/// COMPACT-MODE fast serializer for plain data subtrees: no replacer, no
/// allowlist, no indent, and — checked per node — only ordinary objects and
/// unshadowed hole-free dense arrays whose prototype chains provably lack
/// `toJSON`, with data-only own properties. Under those conditions the
/// spec's per-member [[Get]]s are plain slot reads with no observable
/// effects, so the subtree serializes straight off the object storage: no
/// per-member property lookup, no key re-get, no user code can run (which
/// is also what makes holding shared borrows across the recursion safe).
/// `Ok(None)` = something outside the shape appeared — the caller restores
/// `out`/`seen` and re-runs the generic path, whose re-reads observe
/// nothing new (nothing ran in between).
fn json_fast_value(
    vm: &mut Vm,
    value: &Value,
    state: &mut StringifyState,
    out: &mut Vec<u8>,
) -> Result<Option<bool>, Value> {
    Ok(match value {
        Value::Undefined | Value::Uninitialized | Value::Hole | Value::Symbol(_) => Some(false),
        // A BigInt may have a `toJSON` on its prototype chain: the generic
        // walk asks for it, and throws when there is none.
        Value::BigInt(_) => None,
        Value::Null => {
            out.extend_from_slice(b"null");
            Some(true)
        }
        Value::Bool(b) => {
            out.extend_from_slice(if *b {
                b"true".as_slice()
            } else {
                b"false".as_slice()
            });
            Some(true)
        }
        Value::Number(n) => {
            if n.is_finite() {
                crate::vm::push_number_bytes(*n, out);
            } else {
                out.extend_from_slice(b"null");
            }
            Some(true)
        }
        Value::String(s) => {
            json_quote_into(s, out);
            Some(true)
        }
        Value::Object(o) => {
            let mark = out.len();
            let seen_mark = state.seen.len();
            let id = o.ptr_id();
            if state.seen.contains(&id) {
                return Err(vm.throw_type("Converting circular structure to JSON"));
            }
            if !chain_lacks_to_json(o) {
                return Ok(None);
            }
            state.seen.push(id);
            let b = o.borrow();
            let done = 'node: {
                match &b.internal {
                    Internal::Array(arr) if b.own_is_empty() => {
                        out.push(b'[');
                        for (i, v) in arr.iter().enumerate() {
                            if i > 0 {
                                out.push(b',');
                            }
                            if matches!(v, Value::Hole) {
                                // A hole's [[Get]] consults the prototype
                                // chain — outside this path's shape.
                                break 'node None;
                            }
                            match json_fast_value(vm, v, state, out)? {
                                Some(true) => {}
                                Some(false) => out.extend_from_slice(b"null"),
                                None => break 'node None,
                            }
                        }
                        out.push(b']');
                        Some(true)
                    }
                    // Storage order is insertion order; an integer-index
                    // key must come first, ascending, so such an object
                    // takes the generic walk.
                    Internal::Ordinary if !b.is_callable() && !b.has_idx_keys() => {
                        out.push(b'{');
                        let mut first = true;
                        for (k, p) in b.own_iter() {
                            let PropertyKey::Str(ks) = k else {
                                continue; // symbol keys are skipped
                            };
                            if !p.enumerable {
                                continue;
                            }
                            let PropertyKind::Data { value: pv, .. } = &p.kind else {
                                break 'node None; // an accessor could run code
                            };
                            let member_mark = out.len();
                            if !first {
                                out.push(b',');
                            }
                            json_quote_into(ks, out);
                            out.push(b':');
                            match json_fast_value(vm, pv, state, out)? {
                                Some(true) => first = false,
                                Some(false) => out.truncate(member_mark),
                                None => break 'node None,
                            }
                        }
                        out.push(b'}');
                        Some(true)
                    }
                    _ => None,
                }
            };
            drop(b);
            match done {
                Some(d) => {
                    state.seen.pop();
                    Some(d)
                }
                None => {
                    out.truncate(mark);
                    state.seen.truncate(seen_mark);
                    return Ok(None);
                }
            }
        }
    })
}

/// Fast "no `toJSON` anywhere on the prototype chain" test for plain data
/// objects: every level must be an ordinary or dense-array object (ordinary
/// [[Get]] for a string key, no interceptors) whose own storage provably
/// lacks the key. `false` means "could not prove it" — the caller then
/// performs the real [[Get]]; the skip is sound exactly because a miss on
/// such a chain has no observable effect.
fn chain_lacks_to_json(o: &JsObject) -> bool {
    let mut cur = *o;
    for _ in 0..8 {
        let b = cur.borrow();
        if !matches!(b.internal, Internal::Ordinary | Internal::Array(_)) {
            return false;
        }
        if !b.own_lacks_to_json() {
            return false;
        }
        match &b.proto {
            None => return true,
            Some(p) => {
                let p = *p;
                drop(b);
                cur = p;
            }
        }
    }
    false
}

/// applying toJSON and the function replacer (which both observe `key`).
/// Returns `false` when the value is to be omitted (undefined / function /
/// symbol after transforms) — the caller then truncates whatever prefix it
/// wrote. One shared buffer for the whole tree: no per-node Strings, no
/// joins, no format! assembly (the old shape was ~40% of the round-trip
/// profile in allocator + fmt machinery). Every spec-visible effect
/// ([[Get]] order, toJSON/replacer calls, proxy traps) is unchanged.
fn json_stringify(
    vm: &mut Vm,
    holder: &Value,
    key: &JsString,
    cur_indent: &str,
    state: &mut StringifyState,
    out: &mut Vec<u8>,
) -> Result<bool, Value> {
    let mut value = vm.get_prop(holder, &PropertyKey::Str(key.clone()))?;

    // toJSON: looked up for an Object OR a BigInt value (spec
    // SerializeJSONProperty step 2), called with the value as `this`. Plain
    // data chains provably lacking the key skip the [[Get]] — a miss there
    // has no observable effect, and the per-shape cache proves absence in
    // two cell reads per level.
    if matches!(&value, Value::Object(_) | Value::BigInt(_)) {
        let skip = match &value {
            Value::Object(o) => chain_lacks_to_json(o),
            _ => false,
        };
        if !skip {
            let to_json = vm.get_prop(&value, &PropertyKey::str("toJSON"))?;
            if vm.is_callable(&to_json) {
                let this = value.clone();
                value = vm.call(to_json, this, &[Value::String(key.clone())])?;
            }
        }
    }

    // Function replacer.
    if let Some(rep) = &state.rep_fn {
        let rep = rep.clone();
        value = vm.call(rep, holder.clone(), &[Value::String(key.clone()), value])?;
    }

    // Unwrap boxed primitives (Number/String/Boolean) to their primitive value.
    if let Value::Object(o) = &value {
        // Determine the boxed class and (for Boolean) its primitive without
        // holding the borrow across the reassignment below.
        let (cls, boxed_bool, boxed_bigint) = {
            let b = o.borrow();
            let cls = b.class_name();
            let bb = if let Internal::Boolean(v) = &b.internal {
                Some(*v)
            } else {
                None
            };
            let bi = if let Internal::BigIntObj(n) = &b.internal {
                Some(n.clone())
            } else {
                None
            };
            (cls, bb, bi)
        };
        let boxed = value.clone();
        match cls {
            "Number" => value = Value::Number(vm.to_number(&boxed)?),
            "String" => value = Value::String(vm.to_js_string(&boxed)?),
            "Boolean" => value = Value::Bool(boxed_bool.unwrap_or(false)),
            // A boxed BigInt unwraps to its primitive (step 4.d), which step
            // 10 then rejects with a TypeError.
            "BigInt" => {
                if let Some(n) = boxed_bigint {
                    value = Value::BigInt(n);
                }
            }
            _ => {}
        }
    }

    if let Value::BigInt(_) = &value {
        return Err(vm.throw_type("Do not know how to serialize a BigInt"));
    }
    Ok(match &value {
        Value::Undefined
        | Value::Uninitialized
        | Value::Hole
        | Value::Symbol(_)
        | Value::BigInt(_) => false,
        Value::Null => {
            out.extend_from_slice(b"null");
            true
        }
        Value::Bool(b) => {
            out.extend_from_slice(if *b {
                b"true".as_slice()
            } else {
                b"false".as_slice()
            });
            true
        }
        Value::Number(n) => {
            if n.is_finite() {
                crate::vm::push_number_bytes(*n, out);
            } else {
                out.extend_from_slice(b"null");
            }
            true
        }
        Value::String(s) => {
            json_quote_into(s, out);
            true
        }
        Value::Object(o) => {
            if o.borrow().is_callable() {
                return Ok(false);
            }
            // Compact plain subtrees serialize straight off the storage
            // (see `json_fast_value`); anything outside that shape falls
            // through to the generic walk below with `out` untouched.
            if state.rep_fn.is_none() && state.rep_list.is_none() && state.indent.is_empty() {
                if let Some(done) = json_fast_value(vm, &value, state, out)? {
                    return Ok(done);
                }
            }
            let id = o.ptr_id();
            if state.seen.contains(&id) {
                return Err(vm.throw_type("Converting circular structure to JSON"));
            }
            state.seen.push(id);
            let is_array = crate::builtins::fundamental::is_array_exotic(vm, o)?;
            // Pretty-print separators — ALL empty in the common compact
            // mode, so assembly below is pure buffer pushes.
            let (new_indent, nl, close_nl, sp) = if state.indent.is_empty() {
                (String::new(), String::new(), String::new(), "")
            } else {
                let ni = format!("{cur_indent}{}", state.indent);
                let nl = format!("\n{ni}");
                (ni, nl, format!("\n{cur_indent}"), " ")
            };
            if is_array {
                // SerializeJSONArray reads `length` via [[Get]] (a proxy trap
                // fires) and ToLength; elements go through [[Get]] too.
                let len_v = vm.get_prop(&value, &PropertyKey::str("length"))?;
                let len = vm.to_length(&len_v)?;
                out.push(b'[');
                if len != 0 {
                    for i in 0..len {
                        if i > 0 {
                            out.push(b',');
                        }
                        out.extend_from_slice(nl.as_bytes());
                        let k = JsString::from(i.to_string());
                        if !json_stringify(vm, &value, &k, &new_indent, state, out)? {
                            out.extend_from_slice(b"null");
                        }
                    }
                    out.extend_from_slice(close_nl.as_bytes());
                }
                out.push(b']');
            } else {
                // Property key list: the allowlist if present, else all enumerable
                // own string keys.
                let keys: Vec<JsString> = if let Some(list) = &state.rep_list {
                    list.clone()
                } else {
                    // EnumerableOwnPropertyNames via [[OwnPropertyKeys]] +
                    // [[GetOwnProperty]] (proxy-aware); JSON keeps string keys.
                    vm.enumerable_own_keys_dyn(o)?
                        .into_iter()
                        .filter_map(|k| match k {
                            PropertyKey::Str(s) => Some(s),
                            PropertyKey::Sym(_) => None,
                        })
                        .collect()
                };
                out.push(b'{');
                let mut first = true;
                for k in keys {
                    // Write the member prefix, then the value; an OMITTED
                    // member (undefined/function/symbol) truncates the
                    // prefix back off. Side effects (getters, toJSON, the
                    // replacer) still ran — exactly as the spec orders.
                    let mark = out.len();
                    if !first {
                        out.push(b',');
                    }
                    out.extend_from_slice(nl.as_bytes());
                    json_quote_into(&k, out);
                    out.push(b':');
                    out.extend_from_slice(sp.as_bytes());
                    if json_stringify(vm, &value, &k, &new_indent, state, out)? {
                        first = false;
                    } else {
                        out.truncate(mark);
                    }
                }
                if !first {
                    out.extend_from_slice(close_nl.as_bytes());
                }
                out.push(b'}');
            }
            state.seen.pop();
            true
        }
    })
}
