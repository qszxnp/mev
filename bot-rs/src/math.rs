use alloy_primitives::U256;

// Morpho Blue math constants
pub const WAD: u128 = 1_000_000_000_000_000_000; // 1e18
pub const ORACLE_PRICE_SCALE: u128 = 1_000_000_000_000_000_000_000_000_000_000_000_000; // 1e36
pub const VIRTUAL_ASSETS: u128 = 1;
pub const VIRTUAL_SHARES: u128 = 1_000_000; // 1e6
pub const LIQ_CURSOR: u128 = 300_000_000_000_000_000; // 0.3e18
pub const MAX_LIF: u128 = 1_150_000_000_000_000_000; // 1.15e18

/// Compute Morpho Blue Liquidation Incentive Factor (WAD-scaled).
pub fn morpho_lif(lltv: U256) -> U256 {
    let wad = U256::from(WAD);
    let cursor = U256::from(LIQ_CURSOR);
    let max_lif = U256::from(MAX_LIF);

    if lltv >= wad {
        return wad;
    }
    let sub = (cursor * (wad - lltv)) / wad;
    if sub >= wad {
        return max_lif;
    }
    let denom = wad - sub;
    let val = (wad * wad) / denom;
    if val > max_lif {
        max_lif
    } else {
        val
    }
}

/// Morpho Blue `toAssetsUp(shares, totalAssets, totalShares)`.
pub fn morpho_to_assets_up(shares: U256, total_assets: U256, total_shares: U256) -> U256 {
    let num = shares * (total_assets + U256::from(VIRTUAL_ASSETS));
    let den = total_shares + U256::from(VIRTUAL_SHARES);
    (num + den - U256::from(1u64)) / den
}

/// Morpho Blue `toAssetsDown(shares, totalAssets, totalShares)` (floor division).
pub fn morpho_to_assets_down(shares: U256, total_assets: U256, total_shares: U256) -> U256 {
    let num = shares * (total_assets + U256::from(VIRTUAL_ASSETS));
    let den = total_shares + U256::from(VIRTUAL_SHARES);
    num / den
}

/// Interest Morpho will add to `borrowed` once accrued: `wMulDown(borrowed, wTaylorCompounded(rate, elapsed))`.
pub fn morpho_interest(borrowed: U256, rate_per_sec: U256, elapsed: U256) -> U256 {
    let wad = U256::from(WAD);
    let first = rate_per_sec * elapsed;
    let second = first * first / (U256::from(2u64) * wad);
    let third = second * first / (U256::from(3u64) * wad);
    borrowed * (first + second + third) / wad
}

/// Convert a `U256` token amount to human `f64` using `decimals`.
pub fn u256_to_f64(val: U256, decimals: u8) -> f64 {
    let s = val.to_string();
    let raw = s.parse::<f64>().unwrap_or(0.0);
    if decimals == 0 {
        raw
    } else {
        raw / 10f64.powi(decimals as i32)
    }
}

/// Spot price of 1 token0 expressed in token1 units.
pub fn spot_price(r0: U256, r1: U256, dec0: u8, dec1: u8) -> f64 {
    if r0.is_zero() || r1.is_zero() {
        return 0.0;
    }
    let n0 = u256_to_f64(r0, dec0);
    let n1 = u256_to_f64(r1, dec1);
    if n0 == 0.0 {
        0.0
    } else {
        n1 / n0
    }
}

/// Exact Uniswap V2 integer `getAmountOut` with configurable fee in basis points (e.g. 30 = 0.30%).
pub fn univ2_get_amount_out(
    amount_in: U256,
    reserve_in: U256,
    reserve_out: U256,
    fee_bps: u64,
) -> U256 {
    if amount_in.is_zero() || reserve_in.is_zero() || reserve_out.is_zero() || fee_bps >= 10_000 {
        return U256::ZERO;
    }
    let fee_factor = U256::from(10_000u64 - fee_bps);
    let denom_scale = U256::from(10_000u64);
    let amount_in_with_fee = amount_in * fee_factor;
    let numerator = amount_in_with_fee * reserve_out;
    let denominator = reserve_in * denom_scale + amount_in_with_fee;
    numerator / denominator
}

/// Exact constant-product output with the fee in millionths.
pub fn univ2_amount_out_ppm(amount_in: U256, reserve_in: U256, reserve_out: U256, fee_ppm: u32) -> U256 {
    if amount_in.is_zero() || reserve_in.is_zero() || reserve_out.is_zero() || fee_ppm >= 1_000_000 {
        return U256::ZERO;
    }
    let paid = amount_in * U256::from(1_000_000 - fee_ppm);
    paid * reserve_out / (reserve_in * U256::from(1_000_000u64) + paid)
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct TwoPoolArbQuote {
    /// Optimal borrow/input amount in base token (e.g. WETH).
    pub optimal_amount_in: U256,
    /// Intermediate token received from first pool.
    pub mid_amount_out: U256,
    /// Final base token received from second pool.
    pub final_amount_out: U256,
    /// Gross profit in base token (`final_amount_out - optimal_amount_in`).
    pub gross_profit: U256,
}

/// Exact two-hop round-trip profit in base token for UniV2-style constant-product pools:
/// `base -> mid` on pool A, then `mid -> base` on pool B.
pub fn eval_two_pool_arb(
    amount_in: U256,
    a_base_res: U256,
    a_mid_res: U256,
    a_fee_bps: u64,
    b_mid_res: U256,
    b_base_res: U256,
    b_fee_bps: u64,
) -> TwoPoolArbQuote {
    let mid_out = univ2_get_amount_out(amount_in, a_base_res, a_mid_res, a_fee_bps);
    let final_out = univ2_get_amount_out(mid_out, b_mid_res, b_base_res, b_fee_bps);
    let profit = if final_out > amount_in {
        final_out - amount_in
    } else {
        U256::ZERO
    };
    TwoPoolArbQuote {
        optimal_amount_in: amount_in,
        mid_amount_out: mid_out,
        final_amount_out: final_out,
        gross_profit: profit,
    }
}

/// Find the optimal integer `amount_in` maximizing profit for a concave two-pool
/// constant-product arbitrage cycle using unimodal ternary search over `U256`
/// (exact integer outputs, zero floating-point drift).
pub fn find_optimal_v2_arb(
    a_base_res: U256,
    a_mid_res: U256,
    a_fee_bps: u64,
    b_mid_res: U256,
    b_base_res: U256,
    b_fee_bps: u64,
) -> Option<TwoPoolArbQuote> {
    if a_base_res.is_zero() || a_mid_res.is_zero() || b_mid_res.is_zero() || b_base_res.is_zero() {
        return None;
    }

    // Check marginal profitability (slope at dx -> 0 > 1) using exact f64 pre-filter:
    let f_a = (10_000 - a_fee_bps) as f64 / 10_000.0;
    let f_b = (10_000 - b_fee_bps) as f64 / 10_000.0;
    let ra_b = u256_to_f64(a_base_res, 0);
    let ra_m = u256_to_f64(a_mid_res, 0);
    let rb_m = u256_to_f64(b_mid_res, 0);
    let rb_b = u256_to_f64(b_base_res, 0);
    let marginal_rate = (ra_m / ra_b) * f_a * (rb_b / rb_m) * f_b;
    if marginal_rate <= 1.0 {
        return None;
    }

    // Analytical optimum approximation for constant-product two-pool arb:
    // r_out_eff = f_a * f_b * (ra_m * rb_b) / (ra_b * rb_m)
    // x* = (sqrt(ra_b * ra_m * rb_m * rb_b * f_a * f_b) - ra_b * rb_m) / (f_a * (rb_m + ra_m * f_b))
    let k = (ra_b * ra_m * rb_m * rb_b * f_a * f_b).sqrt();
    let num = k - ra_b * rb_m;
    let den = f_a * (rb_m + ra_m * f_b);
    if num <= 0.0 || den <= 0.0 {
        return None;
    }
    let approx = (num / den).min(ra_b * 0.99);
    if approx < 1.0 {
        return None;
    }

    // Bracket tightly around analytical optimum, then refine with integer ternary search
    let hi_f = (approx * 1.5).max(approx + 100.0).min(ra_b);
    let mut lo = U256::from(1u64);
    let mut hi = f64_to_u256(hi_f);
    if hi <= lo {
        return None;
    }

    let signed_pnl = |x: U256| -> i128 {
        let q = eval_two_pool_arb(x, a_base_res, a_mid_res, a_fee_bps, b_mid_res, b_base_res, b_fee_bps);
        if q.final_amount_out >= x {
            let diff = q.final_amount_out - x;
            diff.try_into().unwrap_or(i128::MAX)
        } else {
            let diff = x - q.final_amount_out;
            -diff.try_into().unwrap_or(i128::MAX)
        }
    };

    let three = U256::from(3u64);
    for _ in 0..160 {
        if hi - lo <= three {
            break;
        }
        let m1 = lo + (hi - lo) / three;
        let m2 = hi - (hi - lo) / three;
        if signed_pnl(m1) < signed_pnl(m2) {
            lo = m1;
        } else {
            hi = m2;
        }
    }

    let mut best: Option<TwoPoolArbQuote> = None;
    let mut x = lo;
    while x <= hi {
        let q = eval_two_pool_arb(x, a_base_res, a_mid_res, a_fee_bps, b_mid_res, b_base_res, b_fee_bps);
        if !q.gross_profit.is_zero() {
            match best {
                None => best = Some(q),
                Some(b) if q.gross_profit > b.gross_profit => best = Some(q),
                _ => {}
            }
        }
        if x == hi {
            break;
        }
        x += U256::from(1u64);
    }

    best
}

fn f64_to_u256(v: f64) -> U256 {
    if !v.is_finite() || v <= 0.0 {
        return U256::ZERO;
    }
    let s = format!("{:.0}", v.floor());
    U256::from_str_radix(&s, 10).unwrap_or(U256::ZERO)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_morpho_lif_bounds() {
        let lltv_86 = U256::from(860_000_000_000_000_000u128);
        let lif_86 = morpho_lif(lltv_86);
        // 1 / (1 - 0.3 * 0.14) = 1 / 0.958 ~= 1.043841336
        assert!(lif_86 > U256::from(1_043_800_000_000_000_000u128));
        assert!(lif_86 < U256::from(1_043_900_000_000_000_000u128));

        let lltv_low = U256::from(500_000_000_000_000_000u128);
        assert_eq!(morpho_lif(lltv_low), U256::from(MAX_LIF));
    }

    #[test]
    fn test_morpho_to_assets_up_rounds_up() {
        let assets = morpho_to_assets_up(
            U256::from(1_000_000u64),
            U256::from(100u64),
            U256::from(2_000_000u64),
        );
        // num = 1e6 * 101 = 101_000_000, den = 3_000_000 -> ceil = 34
        assert_eq!(assets, U256::from(34u64));
    }

    #[test]
    fn test_univ2_get_amount_out_exact() {
        let amount_in = U256::from(1_000_000_000_000_000_000u128); // 1 WETH
        let res_in = U256::from(100_000_000_000_000_000_000u128); // 100 WETH
        let res_out = U256::from(300_000_000_000u128); // 300,000 USDC
        let out = univ2_get_amount_out(amount_in, res_in, res_out, 30);
        // 997 * 300000e6 / (100*1000 + 997) = 299_100_000_000_000 / 100_997 = 2961474103
        assert_eq!(out, U256::from(2_961_474_103u64));
    }

    #[test]
    fn test_find_optimal_v2_arb_no_arb_when_equal() {
        let r_base = U256::from(1000u128 * 10u128.pow(18));
        let r_mid = U256::from(3_000_000u128 * 10u128.pow(6));
        let res = find_optimal_v2_arb(r_base, r_mid, 30, r_mid, r_base, 30);
        assert!(res.is_none());
    }

    #[test]
    fn test_morpho_to_assets_down_rounds_floor() {
        let assets = morpho_to_assets_down(
            U256::from(1_000_000u64),
            U256::from(100u64),
            U256::from(2_000_000u64),
        );
        // floor(101_000_000 / 3_000_000) = 33
        assert_eq!(assets, U256::from(33u64));
    }

    #[test]
    fn test_find_optimal_v2_arb_profitable_spread() {
        let e18 = 10u128.pow(18);
        let e6 = 10u128.pow(6);
        // Pool A: 1 WETH = 3200 USDC (cheaper USDC -> get more USDC per WETH)
        let a_base = U256::from(1_000u128 * e18);
        let a_mid = U256::from(3_200_000u128 * e6);
        // Pool B: 1 WETH = 3000 USDC (expensive USDC -> sell USDC back for more WETH)
        let b_mid = U256::from(3_000_000u128 * e6);
        let b_base = U256::from(1_000u128 * e18);

        let q = find_optimal_v2_arb(a_base, a_mid, 30, b_mid, b_base, 30).expect("must find arb");
        assert!(q.gross_profit > U256::ZERO);
        // Check neighboring amounts don't beat optimum
        let left = eval_two_pool_arb(q.optimal_amount_in - U256::from(e18), a_base, a_mid, 30, b_mid, b_base, 30);
        let right = eval_two_pool_arb(q.optimal_amount_in + U256::from(e18), a_base, a_mid, 30, b_mid, b_base, 30);
        assert!(q.gross_profit >= left.gross_profit);
        assert!(q.gross_profit >= right.gross_profit);
    }
}
