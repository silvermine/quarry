//! Math with JavaScript's exact results. `Math.min` and `Math.max` return NaN when either
//! side is NaN, where Rust's `f64::min` and `f64::max` return the other side. The natural
//! logarithm comes out exactly as JavaScript's `Math.log` gives it: V8 computes it with
//! fdlibm's `e_log.c`, which the platform's `ln` does not always match in the last place,
//! and a score that feeds a ranking must come out the same in every implementation that
//! reads or writes an index. V8 on arm64 is built with fused multiply-add contraction,
//! so that form is chosen there.

// The constants keep fdlibm's digits exactly as `e_log.c` writes them.
#![allow(clippy::excessive_precision)]

const LN2_HI: f64 = 6.93147180369123816490e-01;
const LN2_LO: f64 = 1.90821492927058770002e-10;
const TWO54: f64 = 1.80143985094819840000e+16;
const LG1: f64 = 6.666666666666735130e-01;
const LG2: f64 = 3.999999999940941908e-01;
const LG3: f64 = 2.857142874366239149e-01;
const LG4: f64 = 2.222219843214978396e-01;
const LG5: f64 = 1.818357216161805012e-01;
const LG6: f64 = 1.531383769920937332e-01;
const LG7: f64 = 1.479819860511658591e-01;

pub fn log_plain(mut x: f64) -> f64 {
   let mut hx = (x.to_bits() >> 32) as i32;
   let lx = x.to_bits() as u32;
   let mut k: i32 = 0;

   if hx < 0x00100000 {
      if ((hx & 0x7fffffff) as u32 | lx) == 0 {
         return f64::NEG_INFINITY;
      }
      if hx < 0 {
         return f64::NAN;
      }
      k -= 54;
      x *= TWO54;
      hx = (x.to_bits() >> 32) as i32;
   }
   if hx >= 0x7ff00000 {
      return x + x;
   }
   k += (hx >> 20) - 1023;
   hx &= 0x000fffff;
   let i = (hx + 0x95f64) & 0x100000;
   x = f64::from_bits(((((hx | (i ^ 0x3ff00000)) as u32) as u64) << 32) | (x.to_bits() & 0xffffffff));
   k += i >> 20;
   let f = x - 1.0;
   if (0x000fffff & (2 + hx)) < 3 {
      if f == 0.0 {
         if k == 0 {
            return 0.0;
         }
         let dk = k as f64;
         return dk * LN2_HI + dk * LN2_LO;
      }
      let r = f * f * (0.5 - 0.33333333333333333 * f);
      if k == 0 {
         return f - r;
      }
      let dk = k as f64;
      return dk * LN2_HI - ((r - dk * LN2_LO) - f);
   }
   let s = f / (2.0 + f);
   let dk = k as f64;
   let z = s * s;
   let mut i = hx - 0x6147a;
   let w = z * z;
   let j = 0x6b851 - hx;
   let t1 = w * (LG2 + w * (LG4 + w * LG6));
   let t2 = z * (LG1 + w * (LG3 + w * (LG5 + w * LG7)));
   i |= j;
   let r = t2 + t1;
   if i > 0 {
      let hfsq = 0.5 * f * f;
      if k == 0 {
         return f - (hfsq - s * (hfsq + r));
      }
      return dk * LN2_HI - ((hfsq - (s * (hfsq + r) + dk * LN2_LO)) - f);
   }
   if k == 0 {
      return f - s * (f - r);
   }
   dk * LN2_HI - ((s * (f - r) - dk * LN2_LO) - f)
}

pub fn log_fma(mut x: f64) -> f64 {
   let mut hx = (x.to_bits() >> 32) as i32;
   let lx = x.to_bits() as u32;
   let mut k: i32 = 0;

   if hx < 0x00100000 {
      if ((hx & 0x7fffffff) as u32 | lx) == 0 {
         return f64::NEG_INFINITY;
      }
      if hx < 0 {
         return f64::NAN;
      }
      k -= 54;
      x *= TWO54;
      hx = (x.to_bits() >> 32) as i32;
   }
   if hx >= 0x7ff00000 {
      return x + x;
   }
   k += (hx >> 20) - 1023;
   hx &= 0x000fffff;
   let i = (hx + 0x95f64) & 0x100000;
   x = f64::from_bits(((((hx | (i ^ 0x3ff00000)) as u32) as u64) << 32) | (x.to_bits() & 0xffffffff));
   k += i >> 20;
   let f = x - 1.0;
   if (0x000fffff & (2 + hx)) < 3 {
      if f == 0.0 {
         if k == 0 {
            return 0.0;
         }
         let dk = k as f64;
         return dk.mul_add(LN2_HI, dk * LN2_LO);
      }
      let r = f * f * (-0.33333333333333333f64).mul_add(f, 0.5);
      if k == 0 {
         return f - r;
      }
      let dk = k as f64;
      return dk.mul_add(LN2_HI, -((dk.mul_add(-LN2_LO, r)) - f));
   }
   let s = f / (2.0 + f);
   let dk = k as f64;
   let z = s * s;
   let mut i = hx - 0x6147a;
   let w = z * z;
   let j = 0x6b851 - hx;
   let t1 = w * w.mul_add(w.mul_add(LG6, LG4), LG2);
   let t2 = z * w.mul_add(w.mul_add(w.mul_add(LG7, LG5), LG3), LG1);
   i |= j;
   let r = t2 + t1;
   if i > 0 {
      let hfsq = 0.5 * f * f;
      if k == 0 {
         return f - (-s).mul_add(hfsq + r, hfsq);
      }
      return dk.mul_add(LN2_HI, -((hfsq - s.mul_add(hfsq + r, dk * LN2_LO)) - f));
   }
   if k == 0 {
      return (-s).mul_add(f - r, f);
   }
   dk.mul_add(LN2_HI, -((s.mul_add(f - r, -(dk * LN2_LO))) - f))
}

/// `Math.min`: a NaN on either side is the result.
#[inline]
pub fn js_min(a: f64, b: f64) -> f64 {
   if a.is_nan() || b.is_nan() {
      return f64::NAN;
   }
   a.min(b)
}

/// `Math.max`: a NaN on either side is the result.
#[inline]
pub fn js_max(a: f64, b: f64) -> f64 {
   if a.is_nan() || b.is_nan() {
      return f64::NAN;
   }
   a.max(b)
}

/// `Math.log` as V8 computes it on this architecture.
pub fn js_log(x: f64) -> f64 {
   if cfg!(target_arch = "aarch64") {
      log_fma(x)
   } else {
      log_plain(x)
   }
}

#[cfg(test)]
mod tests {
   use super::*;

   #[test]
   fn min_and_max_propagate_nan() {
      assert!(js_min(1.0, f64::NAN).is_nan());
      assert_eq!(js_min(1.0, 0.5), 0.5);
      assert!(js_max(f64::NAN, 0.5).is_nan());
      assert_eq!(js_max(1.0, 0.5), 1.0);
   }
}
