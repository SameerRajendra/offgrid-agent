//! `calculate` (Read tier): exact arithmetic without the sandbox and its
//! approval. Small models add up long lists wrongly, so they should not have to.

use async_trait::async_trait;
use schemars::JsonSchema;
use serde::Deserialize;
use serde_json::Value;

use crate::{RiskTier, Tool, ToolCtx, ToolResult, parse_args, schema_of};

#[derive(Debug, Deserialize, JsonSchema)]
pub struct CalculateArgs {
    /// One or more expressions, e.g. ["14 + 9 + 22", "sum(3, 4.5, 8) / 3", "(120 - 90) / 90 * 100"]. Operators + - * / % ^ and ( ); functions sum, avg, min, max, count, round(x, digits), abs, sqrt. Write numbers without thousands separators.
    pub expressions: Vec<String>,
}

pub struct Calculate;

struct Parser<'a> {
    s: &'a [u8],
    i: usize,
    depth: u32,
}

impl Parser<'_> {
    fn peek(&mut self) -> Option<u8> {
        while self.s.get(self.i).is_some_and(u8::is_ascii_whitespace) {
            self.i += 1;
        }
        self.s.get(self.i).copied()
    }

    fn eat(&mut self, c: u8) -> bool {
        let hit = self.peek() == Some(c);
        self.i += usize::from(hit);
        hit
    }

    fn sum(&mut self) -> Result<f64, String> {
        self.depth += 1;
        if self.depth > 100 {
            return Err("nested too deeply".into());
        }
        let mut v = self.product()?;
        loop {
            if self.eat(b'+') {
                v += self.product()?;
            } else if self.eat(b'-') {
                v -= self.product()?;
            } else {
                self.depth -= 1;
                return Ok(v);
            }
        }
    }

    fn product(&mut self) -> Result<f64, String> {
        let mut v = self.signed()?;
        loop {
            if self.eat(b'*') {
                v *= self.signed()?;
            } else if self.eat(b'/') {
                let d = self.signed()?;
                if d == 0.0 {
                    return Err("division by zero".into());
                }
                v /= d;
            } else if self.eat(b'%') {
                let d = self.signed()?;
                if d == 0.0 {
                    return Err("division by zero".into());
                }
                v %= d;
            } else {
                return Ok(v);
            }
        }
    }

    /// A sign binds weaker than a power: -2^2 is -4.
    fn signed(&mut self) -> Result<f64, String> {
        let mut neg = false;
        loop {
            if self.eat(b'-') {
                neg = !neg;
            } else if !self.eat(b'+') {
                break;
            }
        }
        let base = self.atom()?;
        let v = if self.eat(b'^') {
            self.depth += 1;
            if self.depth > 100 {
                return Err("nested too deeply".into());
            }
            let e = self.signed()?;
            self.depth -= 1;
            base.powf(e)
        } else {
            base
        };
        Ok(if neg { -v } else { v })
    }

    fn atom(&mut self) -> Result<f64, String> {
        let Some(c) = self.peek() else { return Err("the expression ends too early".into()) };
        let from = self.i;
        if self.eat(b'(') {
            let v = self.sum()?;
            return if self.eat(b')') { Ok(v) } else { Err("a closing ) is missing".into()) };
        }
        if c.is_ascii_digit() || c == b'.' {
            while self.s.get(self.i).is_some_and(|c| c.is_ascii_digit() || *c == b'.') {
                self.i += 1;
            }
            let t = String::from_utf8_lossy(&self.s[from..self.i]).into_owned();
            return t.parse().map_err(|_| format!("{t:?} is not a number"));
        }
        while self.s.get(self.i).is_some_and(u8::is_ascii_alphabetic) {
            self.i += 1;
        }
        let name = String::from_utf8_lossy(&self.s[from..self.i]).to_lowercase();
        if name.is_empty() || !self.eat(b'(') {
            return Err(format!("unexpected {:?} at position {}", String::from_utf8_lossy(&self.s[from..]).chars().take(12).collect::<String>(), from + 1));
        }
        let mut a = Vec::new();
        if !self.eat(b')') {
            loop {
                a.push(self.sum()?);
                if self.eat(b')') {
                    break;
                }
                if !self.eat(b',') {
                    return Err(format!("expected , or ) in {name}(...)"));
                }
            }
        }
        let total: f64 = a.iter().sum();
        match (name.as_str(), a.len()) {
            ("sum", _) => Ok(total),
            ("count", n) => Ok(n as f64),
            ("avg" | "mean" | "average", 1..) => Ok(total / a.len() as f64),
            ("min", 1..) => Ok(a.iter().copied().fold(f64::INFINITY, f64::min)),
            ("max", 1..) => Ok(a.iter().copied().fold(f64::NEG_INFINITY, f64::max)),
            ("abs", 1) => Ok(a[0].abs()),
            ("sqrt", 1) => Ok(a[0].sqrt()),
            ("round", 1) => Ok(a[0].round()),
            ("round", 2) => {
                let f = 10f64.powi(a[1].clamp(0.0, 12.0) as i32);
                Ok((a[0] * f).round() / f)
            }
            _ => Err(format!("{name} with {} values is not known; functions: sum, avg, min, max, count, round, abs, sqrt", a.len())),
        }
    }
}

fn evaluate(e: &str) -> Result<f64, String> {
    let e = e.trim().trim_end_matches('=').replace('×', "*").replace('÷', "/").replace('−', "-").replace("**", "^");
    let mut p = Parser { s: e.as_bytes(), i: 0, depth: 0 };
    let v = p.sum()?;
    if p.peek().is_some() {
        return Err(format!("unexpected {:?} at position {}", String::from_utf8_lossy(&p.s[p.i..]).chars().take(12).collect::<String>(), p.i + 1));
    }
    if v.is_finite() { Ok(v) } else { Err("the result is not a finite number".into()) }
}

/// Without the noise of binary fractions (0.1 + 0.2).
fn show(v: f64) -> String {
    let v = v + 0.0; // -0 becomes 0
    if v == v.trunc() && v.abs() < 9e15 {
        return format!("{v:.0}");
    }
    if v.abs() >= 1e15 || v.abs() < 1e-6 {
        return format!("{v:e}");
    }
    let digits = (12 - v.abs().log10().floor() as i32).clamp(0, 15) as usize;
    let s = format!("{v:.digits$}");
    if s.contains('.') { s.trim_end_matches('0').trim_end_matches('.').to_string() } else { s }
}

#[async_trait]
impl Tool for Calculate {
    fn name(&self) -> &'static str {
        "calculate"
    }
    fn description(&self) -> &'static str {
        "Exact arithmetic: totals, averages, differences, percentages. Use it whenever you add more than two numbers or need a precise result; never add up a list yourself."
    }
    fn parameters(&self) -> Value {
        schema_of::<CalculateArgs>()
    }
    fn risk(&self) -> RiskTier {
        RiskTier::Read
    }
    async fn execute(&self, args: Value, _ctx: &ToolCtx) -> ToolResult {
        let a: CalculateArgs = match parse_args(self.name(), args) {
            Ok(a) => a,
            Err(e) => return e,
        };
        if a.expressions.is_empty() {
            return ToolResult::err("expressions is empty");
        }
        let results: Vec<_> = a.expressions.iter().map(|e| (e.trim(), evaluate(e))).collect();
        let lines: Vec<String> = results.iter().map(|(e, r)| match r {
            Ok(v) => format!("{e} = {}", show(*v)),
            Err(m) => format!("{e}: error: {m}"),
        }).collect();
        let text = lines.join("\n");
        if results.iter().all(|r| r.1.is_err()) { ToolResult::err(text) } else { ToolResult::ok(text.clone(), crate::util::first_line(&text, 100)) }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn calculates() {
        for (e, want) in [
            ("14 + 9 + 22 + 17 + 8 + 13 + 26 + 11 + 19 + 16 + 12 + 21 + 7 + 15 + 24 + 10 =", "244"),
            ("0.1 + 0.2", "0.3"),
            ("-2^2 + 2 ** 3 ^ 2", "508"),
            ("2 - 3 - 4 * (1 - 2)", "3"),
            ("sum(1, 2.5, 3) / count(1,2,3)", "2.166666666667"),
            ("round(avg(1, 2, 2), 2)", "1.67"),
            ("max(3, -7) - min(3, -7)", "10"),
            ("17 % 5 × 3", "6"),
            ("1234567.891 * 1000", "1234567891"),
            ("sum()", "0"),
        ] {
            assert_eq!(evaluate(e).map(show).as_deref(), Ok(want), "{e}");
        }
        for e in ["", "1 +", "1 / 0", "1,234 + 1", "(1", "1.2.3", "foo(1)", "2 3", "sqrt(-1)", "é"] {
            assert!(evaluate(e).is_err(), "{e}");
        }
        assert!(evaluate(&"(".repeat(100_000)).is_err());
        assert!(evaluate(&format!("1{}", "^1".repeat(100_000))).is_err());
        assert!(evaluate(&format!("{}1", "-".repeat(100_001))).is_ok());
    }
}
