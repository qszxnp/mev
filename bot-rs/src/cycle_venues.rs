//! Trading venues for `cycle_bot`: which pools exist, how to price them, how to swap through them.
//!
//! Three families, by how a price is obtained every block:
//!   * constant product (Uniswap V2 and forks): reserves, integer maths;
//!   * concentrated liquidity (Uniswap V3 and forks, Uniswap V4): price, liquidity and ticks;
//!   * everything else (`Alt`): Curve, Fluid, Metric, V4 pools whose hook sets the price, Bancor,
//!     and conversions at a fixed rate (Sky PSM, DAI/USDS, wstETH, ERC-4626, rETH burn, Lido ARM).
//!     These are sampled at a few sizes with their own quote function and interpolated.
//!
//! Addresses and interfaces were taken from the protocols' own repositories or documentation.

use crate::abi::{
    CallStep, ExactInputSingleParams, IERC20Meta, IQuoterV2, ISwapRouter02, IUniswapV2Factory, IUniswapV2Pair,
    IUniswapV3Factory, IUniswapV3Pool, QuoteParams, WETH,
};
use crate::math::{u256_to_f64, univ2_amount_out_ppm};
use crate::rpc::RpcClient;
use alloy_primitives::{address, aliases::{I24, U24}, keccak256, Address, Bytes, FixedBytes, B256, U160, U256};
use alloy_sol_types::{sol, SolCall, SolValue};
use anyhow::{anyhow, Context, Result};
use futures_util::{stream, StreamExt, TryStreamExt};
use serde_json::Value;
use std::collections::{HashMap, HashSet};
use std::str::FromStr;
use std::time::Duration;

sol! {
    #[derive(Debug, PartialEq, Eq)]
    struct PoolKey { address currency0; address currency1; uint24 fee; int24 tickSpacing; address hooks; }
    struct V4Quote { PoolKey poolKey; bool zeroForOne; uint128 exactAmount; bytes hookData; }
    struct V4Swap { PoolKey poolKey; bool zeroForOne; uint128 amountIn; uint128 amountOutMinimum; bytes hookData; }
    interface IStateView {
        function getSlot0(bytes32 id) external view returns (uint160, int24, uint24, uint24);
        function getLiquidity(bytes32 id) external view returns (uint128);
        function getTickBitmap(bytes32 id, int16 word) external view returns (uint256);
        function getTickLiquidity(bytes32 id, int24 tick) external view returns (uint128, int128);
    }
    interface IV4Quoter { function quoteExactInputSingle(V4Quote params) external returns (uint256, uint256); }
    interface IV4Positions { function poolKeys(bytes25 id) external view returns (address, address, uint24, int24, address); }
    interface IUniversalRouter { function execute(bytes commands, bytes[] inputs) external payable; }

    struct ClassicSwap {
        address tokenIn; address tokenOut; uint24 fee; address recipient; uint256 deadline;
        uint256 amountIn; uint256 amountOutMinimum; uint160 sqrtPriceLimitX96;
    }
    interface IClassicRouter { function exactInputSingle(ClassicSwap params) external payable returns (uint256); }
    struct ClSwap {
        address tokenIn; address tokenOut; int24 tickSpacing; address recipient; uint256 deadline;
        uint256 amountIn; uint256 amountOutMinimum; uint160 sqrtPriceLimitX96;
    }
    interface IClRouter { function exactInputSingle(ClSwap params) external payable returns (uint256); }
    interface IClFactory {
        function getPool(address a, address b, int24 tickSpacing) external view returns (address);
        function tickSpacings() external view returns (int24[]);
    }
    interface IClPool {
        function fee() external view returns (uint24);
        function tickSpacing() external view returns (int24);
        function tickBitmap(int16 word) external view returns (uint256);
        function ticks(int24 tick) external view returns (uint128, int128);
    }

    interface ICurveRegistry {
        function find_pools_for_coins(address from, address to) external view returns (address[]);
        function get_coin_indices(address pool, address from, address to) external view returns (int128, int128, bool);
    }
    interface ICurveStable {
        function get_dy(int128 i, int128 j, uint256 dx) external view returns (uint256);
        function exchange(int128 i, int128 j, uint256 dx, uint256 min_dy) external payable;
        function get_dy_underlying(int128 i, int128 j, uint256 dx) external view returns (uint256);
        function exchange_underlying(int128 i, int128 j, uint256 dx, uint256 min_dy) external payable;
    }
    interface ICurveCrypto {
        function get_dy(uint256 i, uint256 j, uint256 dx) external view returns (uint256);
        function exchange(uint256 i, uint256 j, uint256 dx, uint256 min_dy) external payable;
    }
    interface IFluidResolver {
        function getAllPoolsReservesAdjusted() external;
        function estimateSwapIn(address dex, bool swap0to1, uint256 amountIn, uint256 amountOutMin) external payable returns (uint256);
    }
    interface IFluidDex { function swapIn(bool swap0to1, uint256 amountIn, uint256 amountOutMin, address to) external payable returns (uint256); }

    interface IMetricFactory {
        function nextPoolIdx() external view returns (uint256);
        function idxToPool(uint256 idx) external view returns (address);
    }
    interface IMetricPool { function getImmutables() external view; }
    interface IMetricQuoter {
        function quoteLiveExactInSingle(address pool, address sender, bool zeroForOne, uint128 amountIn, uint128 priceLimitX64) external returns (uint256, uint256);
    }
    struct MetricSwap {
        address pool; address tokenIn; address tokenOut; bool zeroForOne; uint128 amountIn; uint128 amountOutMinimum;
        address recipient; uint256 deadline; uint128 priceLimitX64; bytes extensionData;
    }
    interface IMetricRouter { function exactInputSingle(MetricSwap params) external payable returns (uint256); }

    interface IPsm {
        function tin() external view returns (uint256);
        function tout() external view returns (uint256);
        function pocket() external view returns (address);
        function sellGem(address usr, uint256 gemAmt) external returns (uint256);
        function buyGem(address usr, uint256 gemAmt) external returns (uint256);
    }
    interface IDaiUsds {
        function daiToUsds(address usr, uint256 wad) external;
        function usdsToDai(address usr, uint256 wad) external;
    }
    interface IWstEth {
        function getWstETHByStETH(uint256 amount) external view returns (uint256);
        function getStETHByWstETH(uint256 amount) external view returns (uint256);
        function wrap(uint256 amount) external returns (uint256);
        function unwrap(uint256 amount) external returns (uint256);
    }
    interface IVault4626 {
        function previewDeposit(uint256 assets) external view returns (uint256);
        function previewRedeem(uint256 shares) external view returns (uint256);
        function deposit(uint256 assets, address receiver) external returns (uint256);
        function redeem(uint256 shares, address receiver, address owner) external returns (uint256);
    }
    interface IRocketEth {
        function getEthValue(uint256 amount) external view returns (uint256);
        function getTotalCollateral() external view returns (uint256);
        function burn(uint256 amount) external;
    }
    interface IArm {
        function baseAssetConfigs(address asset) external view;
        function traderate0() external view returns (uint256);
        function traderate1() external view returns (uint256);
        function swapExactTokensForTokens(address inToken, address outToken, uint256 amountIn, uint256 amountOutMin, address to) external;
    }
    interface IBancorV3Info { function tradeOutputBySourceAmount(address source, address target, uint256 amount) external view returns (uint256); }
    interface IBancorV3 { function tradeBySourceAmount(address source, address target, uint256 amount, uint256 minReturn, uint256 deadline, address beneficiary) external payable returns (uint256); }
    interface IBancorV2 {
        function conversionPath(address source, address target) external view returns (address[]);
        function rateByPath(address[] path, uint256 amount) external view returns (uint256);
        function convertByPath(address[] path, uint256 amount, uint256 minReturn, address beneficiary, address affiliate, uint256 affiliateFee) external payable returns (uint256);
    }
    interface IWethSwap { function deposit() external payable; function withdraw(uint256 wad) external; }
}

/// How several older protocols spell native ETH.
const ETH_MARK: Address = address!("EeeeeEeeeEeEeeEeEeEeeEEEeeeeEeeeeeeeEEeE");
/// Universal Router shorthand for "the router itself" and "its whole balance".
const ROUTER_SELF: Address = address!("0000000000000000000000000000000000000002");
const WHOLE_BALANCE: U256 = U256::from_limbs([0, 0, 0, 1 << 63]);
/// V4 hook permissions that let a hook change what a swap pays.
const HOOK_TOUCHES_SWAP: u16 = (1 << 7) | (1 << 6) | (1 << 3) | (1 << 2);
const DYNAMIC_FEE: u32 = 0x80_0000;

const V3_FEES: [u32; 4] = [100, 500, 3000, 10_000];
const PANCAKE_FEES: [u32; 4] = [100, 500, 2500, 10_000];
const V4_STANDARD: [(u32, i32); 4] = [(100, 1), (500, 10), (3000, 60), (10_000, 200)];

/// Tokens every pair of which is searched, on every venue. WETH is always token 0. `true` marks
/// tokens that cannot sit in a plain AMM without losing wei to rounding (stETH), so only the
/// venues in `Alt` use them.
const CORE: &[(&str, Address, bool)] = &[
    ("USDC", address!("A0b86991c6218b36c1d19D4a2e9Eb0cE3606eB48"), false),
    ("USDT", address!("dAC17F958D2ee523a2206206994597C13D831ec7"), false),
    ("DAI", address!("6B175474E89094C44Da98b954EedeAC495271d0F"), false),
    ("USDS", address!("dC035D45d973E3EC169d2276DDab16f1e407384F"), false),
    ("WBTC", address!("2260FAC5E5542a773Aa44fBCfeDf7C193bc2C599"), false),
    ("cbBTC", address!("cbB7C0000aB88B473b1f5aFd9ef808440eed33Bf"), false),
    ("wstETH", address!("7f39C581F595B53c5cb19bD0b3f8dA6c935E2Ca0"), false),
    ("stETH", address!("ae7ab96520DE3A18E5e111B5EaAb095312D7fE84"), true),
    ("weETH", address!("Cd5fE23C85820F7B72D0926FC9b05b43E359b7ee"), false),
    ("rETH", address!("ae78736Cd615f374D3085123A210448E74Fc6393"), false),
    ("cbETH", address!("Be9895146f7AF43049ca1c1AE358B0541Ea49704"), false),
    ("USDe", address!("4c9EDD5852cd905f086C759E8383e09bff1E68B3"), false),
    ("sUSDe", address!("9D39A5DE30e57443BfF2A8307A4256c8797A3497"), false),
    ("sUSDS", address!("a3931d71877C0E7a3148CB7Eb4463524FEc27fbD"), false),
    ("sDAI", address!("83F20F44975D03b1b09e64809B757c47f942BEeA"), false),
    ("crvUSD", address!("f939E0A03FB07F59A73314E73794Be0E57ac1b4E"), false),
    ("scrvUSD", address!("0655977FEb2f289A4aB78af67BAB0d17aAb84367"), false),
    ("frxUSD", address!("CAcd6fd266aF91b8AeD52aCCc382b4e165586E29"), false),
    ("FRAX", address!("853d955aCEf822Db058eb8505911ED77F175b99e"), false),
    ("GHO", address!("40D16FC0246aD3160Ccc09B8D0D3A2cD28aE6C2f"), false),
    ("PYUSD", address!("6c3ea9036406852006290770BEdFcAbA0e23A0e8"), false),
    ("RLUSD", address!("8292Bb45bf1Ee4d140127049757C2E0fF06317eD"), false),
    ("USD1", address!("8d0D000Ee44948FC98c9B98A4FA4921476f08B0d"), false),
    ("LUSD", address!("5f98805A4E8be255a32880FDeC7F6728C6568bA0"), false),
    ("EURC", address!("1aBaEA1f7C830bD89Acc67eC4af516284b1bC33c"), false),
    ("tBTC", address!("18084fbA666a33d37592fA2633fD49a74DD93a88"), false),
    ("LBTC", address!("8236a87084f8B84306f72007F36F2618A5634494"), false),
    ("XAUt", address!("68749665FF8D2d112Fa859AA293F07A622782F38"), false),
    ("PAXG", address!("45804880De22913dAFE09f4980848ECE6EcbAf78"), false),
    ("LINK", address!("514910771AF9Ca656af840dff83E8264EcF986CA"), false),
    ("BNT", address!("1F573D6Fb3F13d689FF844B4cE37794d79a7FF1C"), false),
    ("UNI", address!("1f9840a85d5aF5bf1D1762F925BDADdC4201F984"), false),
    ("AAVE", address!("7Fc66500c84A76Ad7e9c93437bFc5Ac33E2DDaE9"), false),
    ("CRV", address!("D533a949740bb3306d119CC777fa900bA034cd52"), false),
    ("CVX", address!("4e3FBD56CD56c3e72c1403e103b45Db9da5B9D2B"), false),
    ("LDO", address!("5A98FcBEA516Cf06857215779Fd812CA3beF1B32"), false),
    ("ENS", address!("C18360217D8F7Ab5e7c516566761Ea12Ce7F9D72"), false),
    ("ENA", address!("57e114B691Db790C35207b2e685D4A43181e6061"), false),
    ("ONDO", address!("fAbA6f8e4a5E8Ab82F62fe7C39859FA577269BE3"), false),
    ("MKR", address!("9f8F72aA9304c8B593d555F12eF6589cC3A579A2"), false),
    ("SKY", address!("56072C95FAA701256059aa122697B133aDEd9279"), false),
    ("MORPHO", address!("58D97B57BB95320F9a05dC918Aef65434969c2B2"), false),
    ("SNX", address!("C011a73ee8576Fb46F5E1c5751cA3B9Fe0af2a6F"), false),
    ("COMP", address!("c00e94Cb662C3520282E6f5717214004A7f26888"), false),
    ("RPL", address!("D33526068D116cE69F19A9ee46F0bd304F21A51f"), false),
    ("BAL", address!("ba100000625a3754423978a60c9317c58a424e3D"), false),
    ("PEPE", address!("6982508145454Ce325dDbE47a25d4ec3d2311933"), false),
    ("SHIB", address!("95aD61b0a150d79219dCF64E1E6Cc01f0B64C4cE"), false),
];
/// Pairs that trade near a fixed rate: Uniswap V4 pools with very small custom fees live here.
const PEGGED: &[&[&str]] = &[
    &["USDC", "USDT", "DAI", "USDS", "USDe", "crvUSD", "frxUSD", "FRAX", "GHO", "PYUSD", "RLUSD", "USD1", "LUSD"],
    &["WETH", "wstETH", "weETH", "rETH", "cbETH"],
    &["WBTC", "cbBTC", "tBTC", "LBTC"],
];
/// Tokens a cycle may start from, i.e. be flash-borrowed in, in order of preference.
pub const LOAN_TOKENS: &[&str] = &["WETH", "USDC", "USDT", "wstETH", "DAI", "USDS", "WBTC", "cbBTC", "weETH", "PYUSD"];
/// Long tail: Uniswap's own default token list. Searched only against WETH, USDC and USDT.
const LONG_TAIL: &str = include_str!("tokens_mainnet.txt");

/// Contract addresses; each can be overridden through the environment to run on a local node.
#[derive(Clone)]
pub struct Venues {
    v2: Vec<(&'static str, Address, u32)>,
    v3: Vec<V3Fork>,
    tick_lens: Address,
    cl_factory: Address,
    cl_router: Address,
    v4_manager: Address,
    v4_view: Address,
    v4_quoter: Address,
    v4_positions: Address,
    universal_router: Address,
    curve_registry: Address,
    fluid_resolver: Address,
    metric_factory: Address,
    metric_quoter: Address,
    metric_router: Address,
    lite_psm: Address,
    usds_psm: Address,
    dai_usds: Address,
    lido_arm: Address,
    bancor_v3: Address,
    bancor_v3_info: Address,
    bancor_v2: Address,
    dexscreener: String,
}

#[derive(Clone)]
struct V3Fork {
    name: &'static str,
    factory: Address,
    quoter: Address,
    router: Address,
    fees: [u32; 4],
    /// SwapRouter02 can spend its own balance; the older routers pull an approved amount.
    push: bool,
}

impl Venues {
    pub fn load() -> Result<Self> {
        fn get(key: &str, default: Address) -> Result<Address> {
            match std::env::var(key) {
                Ok(s) if !s.trim().is_empty() => {
                    Address::from_str(s.trim()).with_context(|| format!("invalid {key}"))
                }
                _ => Ok(default),
            }
        }
        Ok(Self {
            v2: vec![
                ("v2", get("UNIV2_FACTORY", address!("5C69bEe701ef814a2B6a3EDD4B1652CB9cc5aA6f"))?, 3000),
                ("sushi", get("SUSHI_FACTORY", address!("C0AEe478e3658e2610c5F7A4A2E1777cE9e4f2Ac"))?, 3000),
                ("pcs2", get("PANCAKE_V2_FACTORY", address!("1097053Fd2ea711dad45caCcc45EfF7548fCB362"))?, 2500),
            ],
            v3: vec![
                V3Fork {
                    name: "v3",
                    factory: get("UNIV3_FACTORY", address!("1F98431c8aD98523631AE4a59f267346ea31F984"))?,
                    quoter: get("UNIV3_QUOTER_V2", address!("61fFE014bA17989E743c5F6cB21bF9697530B21e"))?,
                    router: get("UNIV3_SWAP_ROUTER02", address!("68b3465833fb72A70ecDF485E0e4C7bD8665Fc45"))?,
                    fees: V3_FEES,
                    push: true,
                },
                V3Fork {
                    name: "pcs3",
                    factory: get("PANCAKE_V3_FACTORY", address!("0BFbCF9fa4f9C56B0F40a671Ad40E0805A091865"))?,
                    quoter: get("PANCAKE_V3_QUOTER", address!("B048Bbc1Ee6b733FFfCFb9e9CeF7375518e25997"))?,
                    router: get("PANCAKE_V3_ROUTER", address!("1b81D678ffb9C0263b24A97847620C99d213eB14"))?,
                    fees: PANCAKE_FEES,
                    push: false,
                },
                V3Fork {
                    name: "sushi3",
                    factory: get("SUSHI_V3_FACTORY", address!("bACEB8eC6b9355Dfc0269C18bac9d6E2Bdc29C4F"))?,
                    quoter: get("SUSHI_V3_QUOTER", address!("64e8802FE490fa7cc61d3463958199161Bb608A7"))?,
                    router: get("SUSHI_V3_ROUTER", address!("2E6cd2d30aa43f40aa81619ff4b6E0a41479B13F"))?,
                    fees: V3_FEES,
                    push: false,
                },
            ],
            tick_lens: get("UNIV3_TICK_LENS", address!("bfd8137f7d1516D3ea5cA83523914859ec47F573"))?,
            cl_factory: get("AERO_CL_FACTORY", address!("F4Fd2E6c5B60c5b365cd1B96DD6245E6D60414c2"))?,
            cl_router: get("AERO_CL_ROUTER", address!("9Ee35Bf1bd69a03c6F0393582030fCe8Bb93D418"))?,
            v4_manager: get("UNIV4_POOL_MANAGER", address!("000000000004444c5dc75cB358380D2e3dE08A90"))?,
            v4_view: get("UNIV4_STATE_VIEW", address!("7fFE42C4a5DEeA5b0feC41C94C136Cf115597227"))?,
            v4_quoter: get("UNIV4_QUOTER", address!("52F0E24D1c21C8A0cB1e5a5dD6198556BD9E1203"))?,
            v4_positions: get("UNIV4_POSITION_MANAGER", address!("bD216513d74C8cf14cf4747E6AaA6420FF64ee9e"))?,
            universal_router: get("UNIVERSAL_ROUTER", address!("66a9893cC07D91D95644AEDD05D03f95e1dBA8Af"))?,
            curve_registry: get("CURVE_META_REGISTRY", address!("F98B45FA17DE75FB1aD0e7aFD971b0ca00e379fC"))?,
            fluid_resolver: get("FLUID_DEX_RESOLVER", address!("C93876C0EEd99645DD53937b25433e311881A27C"))?,
            metric_factory: get("METRIC_FACTORY", address!("2a53833cc95548cf52c7b159110e22D3a9018f32"))?,
            metric_quoter: get("METRIC_QUOTER", address!("3A2fAa92eeC77A0Cc435760A710D7cE13F000D7c"))?,
            metric_router: get("METRIC_ROUTER", address!("fbE0C77E5Ac02bAd241fd430307478Eb91A8A92B"))?,
            lite_psm: get("LITE_PSM", address!("f6e72Db5454dd049d0788e411b06CfAF16853042"))?,
            usds_psm: get("USDS_PSM", address!("A188EEC8F81263234dA3622A406892F3D630f98c"))?,
            dai_usds: get("DAI_USDS", address!("3225737a9Bbb6473CB4a45b7244ACa2BeFdB276A"))?,
            lido_arm: get("LIDO_ARM", address!("85B78AcA6Deae198fBF201c82DAF6Ca21942acc6"))?,
            bancor_v3: get("BANCOR_V3", address!("eEF417e1D5CC832e619ae18D2F140De2999dD4fB"))?,
            bancor_v3_info: get("BANCOR_V3_INFO", address!("8E303D296851B320e6a697bAcB979d13c9D6E760"))?,
            bancor_v2: get("BANCOR_V2", address!("2F9EC37d6CcFFf1caB21733BdaDEdE11c823cCB0"))?,
            dexscreener: std::env::var("DEXSCREENER_URL")
                .unwrap_or_else(|_| "https://api.dexscreener.com".into())
                .trim_end_matches('/')
                .to_string(),
        })
    }

    pub fn v4_manager(&self) -> Address {
        self.v4_manager
    }
    pub fn v3_router(&self) -> Address {
        self.v3[0].router
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Alt {
    /// `i`/`j` are the coin positions of t0/t1.
    Curve { pool: Address, i: u8, j: u8, style: CurveStyle, eth: [bool; 2] },
    Fluid { dex: Address, eth: [bool; 2] },
    Metric { pool: Address },
    /// Uniswap V4 pool whose hook changes the swap.
    V4Hook,
    /// t0 = the 6-decimal stablecoin, t1 = DAI or USDS.
    /// `dai` is what the PSM really pays out: the USDS wrapper uses the DAI buffer underneath.
    Psm { psm: Address, pocket: Address, dai: Address },
    /// t0 = DAI, t1 = USDS.
    DaiUsds,
    /// t0 = stETH, t1 = wstETH.
    WstEth { token: Address },
    /// t0 = asset, t1 = share.
    Vault { vault: Address, redeemable: bool },
    /// t0 = rETH, t1 = WETH; one way.
    RocketBurn { token: Address },
    /// t0 = stETH, t1 = WETH.
    Arm { base: Address },
    BancorV3 { eth: [bool; 2] },
    BancorV2 { path: Vec<Address>, eth: [bool; 2] },
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum CurveStyle {
    Stable,
    Crypto,
    Underlying,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Kind {
    V2,
    /// Index into `Venues::v3`.
    V3(usize),
    /// Aero Slipstream: V3 maths, keyed by tick spacing, fee read from the pool.
    Cl,
    V4,
    Alt(Alt),
}

#[derive(Clone, Debug)]
pub struct Pool {
    pub kind: Kind,
    pub label: String,
    /// Pool contract; for V4 the first 20 bytes of the pool id, shown in logs only.
    pub addr: Address,
    pub id: B256,
    pub key: Option<PoolKey>,
    pub fee: u32,
    pub spacing: i32,
    /// Token indices in the pool's own order.
    pub t0: usize,
    pub t1: usize,
}

impl Pool {
    pub fn has_ticks(&self) -> bool {
        matches!(self.kind, Kind::V3(_) | Kind::Cl | Kind::V4)
    }
    /// Whether a hook is attached, even one that leaves the price alone.
    pub fn hooked(&self) -> bool {
        self.key.as_ref().is_some_and(|k| !k.hooks.is_zero())
    }
    pub fn alt(&self) -> Option<&Alt> {
        match &self.kind {
            Kind::Alt(a) => Some(a),
            _ => None,
        }
    }
    /// Rough gas used only for ranking; the real figure comes from eth_estimateGas.
    pub fn gas(&self) -> u64 {
        match &self.kind {
            Kind::V2 => 75_000,
            Kind::V3(_) => 115_000,
            Kind::Cl => 150_000,
            Kind::V4 => 130_000,
            Kind::Alt(a) => match a {
                Alt::Curve { .. } => 180_000,
                Alt::Fluid { .. } => 220_000,
                Alt::Metric { .. } => 220_000,
                Alt::V4Hook => 200_000,
                Alt::Psm { .. } | Alt::DaiUsds | Alt::Vault { .. } => 130_000,
                Alt::WstEth { .. } | Alt::Arm { .. } => 110_000,
                Alt::RocketBurn { .. } => 120_000,
                Alt::BancorV3 { .. } | Alt::BancorV2 { .. } => 250_000,
            },
        }
    }
    /// Wei lost to rounding or to interest between the quote and the block we land in. The next
    /// step may ask for a fixed amount, so it is told to expect this much less.
    fn haircut(&self, out: U256) -> U256 {
        let part = match &self.kind {
            Kind::V2 | Kind::V3(_) | Kind::V4 => return out,
            // Priced locally in floating point.
            Kind::Cl => out / U256::from(100_000_000u64),
            Kind::Alt(Alt::Psm { .. } | Alt::DaiUsds) => return out,
            Kind::Alt(_) => out / U256::from(10_000_000u64),
        };
        out.saturating_sub(part + U256::from(2u64))
    }
}

/// What is read from every pool every block.
///   V2: a, b = reserves. Tick pools: a = sqrtPriceX96, b = liquidity.
///   Alt: a, b = its own quote for a small trade in each direction, rounded, as a fingerprint.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct State {
    pub a: U256,
    pub b: U256,
    pub tick: i32,
    /// Fee in millionths, indexed by `zero_for_one`.
    pub fee: [u32; 2],
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub struct Leg {
    pub pool: usize,
    pub zero_for_one: bool,
}

pub struct Token {
    pub symbol: String,
    pub addr: Address,
    core: bool,
    alt_only: bool,
}

type Call = (Address, Vec<u8>);

/// Multicall in chunks, a few at a time.
pub async fn multicall(rpc: &RpcClient, calls: Vec<Call>, tag: &str, chunk: usize) -> Result<Vec<Option<Vec<u8>>>> {
    let parts: Vec<Vec<Call>> = calls.chunks(chunk).map(<[Call]>::to_vec).collect();
    let done: Vec<Vec<Option<Vec<u8>>>> = stream::iter(parts)
        .map(|c| async move { rpc.multicall3_at(&c, tag, chunk).await })
        .buffered(4)
        .try_collect()
        .await?;
    Ok(done.into_iter().flatten().collect())
}

pub fn word(b: &[u8], i: usize) -> Option<U256> {
    b.get(i * 32..(i + 1) * 32).map(U256::from_be_slice)
}

fn as_address(w: U256) -> Address {
    Address::from_slice(&w.to_be_bytes::<32>()[12..])
}

/// Low 24 bits as a signed tick.
fn as_tick(w: U256) -> i32 {
    ((w.as_limbs()[0] as u32) << 8) as i32 >> 8
}

fn i24(v: i32) -> I24 {
    I24::try_from(v).unwrap_or(I24::ZERO)
}

fn u128_of(v: U256) -> Option<u128> {
    v.try_into().ok()
}

/// What an `Alt` venue pays for an amount: known locally, or to be asked on chain.
pub enum Quote {
    Known(U256),
    Call(Call),
    Unavailable,
}

impl Alt {
    /// Extra values read every block; `quote` receives them back as words.
    fn params(&self, v: &Venues, t0: Address) -> Vec<Call> {
        let bal = |token, account| (token, IERC20Meta::balanceOfCall { account }.abi_encode());
        match self {
            Alt::Psm { psm, pocket, dai } => vec![
                (*psm, IPsm::tinCall {}.abi_encode()),
                (*psm, IPsm::toutCall {}.abi_encode()),
                bal(t0, *pocket),
                bal(*dai, v.lite_psm),
            ],
            Alt::RocketBurn { token } => vec![(*token, IRocketEth::getTotalCollateralCall {}.abi_encode())],
            Alt::Arm { base } => vec![
                (v.lido_arm, IArm::traderate0Call {}.abi_encode()),
                (v.lido_arm, IArm::traderate1Call {}.abi_encode()),
                bal(WETH, v.lido_arm),
                bal(*base, v.lido_arm),
                (v.lido_arm, IArm::baseAssetConfigsCall { asset: *base }.abi_encode()),
            ],
            _ => vec![],
        }
    }

    fn quote(&self, v: &Venues, pool: &Pool, tokens: [Address; 2], zfo: bool, amount: U256, params: &[Option<U256>]) -> Quote {
        let p = |i: usize| params.get(i).copied().flatten();
        let known = |o: Option<U256>| o.filter(|x| !x.is_zero()).map_or(Quote::Unavailable, Quote::Known);
        let (from, to) = if zfo { (tokens[0], tokens[1]) } else { (tokens[1], tokens[0]) };
        let mark = |t: Address, eth: &[bool; 2], i: bool| if eth[i as usize] { ETH_MARK } else { t };
        match self {
            Alt::Curve { pool, i, j, style, .. } => {
                let (i, j) = if zfo { (*i, *j) } else { (*j, *i) };
                Quote::Call((*pool, match style {
                    CurveStyle::Stable => ICurveStable::get_dyCall { i: i.into(), j: j.into(), dx: amount }.abi_encode(),
                    CurveStyle::Underlying => {
                        ICurveStable::get_dy_underlyingCall { i: i.into(), j: j.into(), dx: amount }.abi_encode()
                    }
                    CurveStyle::Crypto => {
                        ICurveCrypto::get_dyCall { i: U256::from(i), j: U256::from(j), dx: amount }.abi_encode()
                    }
                }))
            }
            Alt::Fluid { dex, .. } => Quote::Call((
                v.fluid_resolver,
                IFluidResolver::estimateSwapInCall {
                    dex: *dex, swap0to1: zfo, amountIn: amount, amountOutMin: U256::ZERO,
                }
                .abi_encode(),
            )),
            Alt::Metric { pool } => match u128_of(amount) {
                Some(amount) => Quote::Call((
                    v.metric_quoter,
                    IMetricQuoter::quoteLiveExactInSingleCall {
                        pool: *pool, sender: v.metric_router, zeroForOne: zfo, amountIn: amount,
                        priceLimitX64: if zfo { 0 } else { u128::MAX },
                    }
                    .abi_encode(),
                )),
                None => Quote::Unavailable,
            },
            Alt::V4Hook => v4_quote(v, pool, zfo, amount).map_or(Quote::Unavailable, Quote::Call),
            Alt::Psm { .. } => {
                let wad = U256::from(10u64).pow(U256::from(18u64));
                let scale = U256::from(1_000_000_000_000u64);
                // The PSM reports `uint256.max` for a direction that is switched off.
                let fee = |i| p(i).filter(|f| *f <= wad);
                known(if zfo {
                    fee(0).zip(p(3)).map(|(tin, room)| {
                        let dai = amount * scale;
                        (dai - dai * tin / wad, room)
                    })
                } else {
                    fee(1).zip(p(2)).map(|(tout, room)| (amount * wad / (scale * (wad + tout)), room))
                }
                .and_then(|(out, room)| (out <= room).then_some(out)))
            }
            Alt::DaiUsds => Quote::Known(amount),
            Alt::WstEth { token } => Quote::Call((*token, if zfo {
                IWstEth::getWstETHByStETHCall { amount }.abi_encode()
            } else {
                IWstEth::getStETHByWstETHCall { amount }.abi_encode()
            })),
            Alt::Vault { vault, redeemable } => match (zfo, redeemable) {
                (true, _) => Quote::Call((*vault, IVault4626::previewDepositCall { assets: amount }.abi_encode())),
                (false, true) => Quote::Call((*vault, IVault4626::previewRedeemCall { shares: amount }.abi_encode())),
                _ => Quote::Unavailable,
            },
            Alt::RocketBurn { token } => {
                // ETH value is at least the rETH amount, so this cannot promise more than is there.
                if zfo && p(0).is_some_and(|room| amount + amount / U256::from(2u64) < room) {
                    Quote::Call((*token, IRocketEth::getEthValueCall { amount }.abi_encode()))
                } else {
                    Quote::Unavailable
                }
            }
            Alt::Arm { .. } => {
                let one = U256::from(10u64).pow(U256::from(36u64));
                let room = p(if zfo { 2 } else { 3 });
                // Newer deployments price each base asset separately (words 4..), older ones expose
                // `traderate1` for base -> WETH and `traderate0` for WETH -> base.
                let (buy, sell, pegged) = (p(4), p(5), p(10));
                let out = match (buy, sell, pegged) {
                    (Some(buy), Some(sell), Some(peg)) if !sell.is_zero() => {
                        if peg.is_zero() {
                            None
                        } else if zfo {
                            Some(amount * buy / one).filter(|o| p(6).is_some_and(|left| *o <= left))
                        } else {
                            Some(amount * one / sell).filter(|o| p(7).is_some_and(|left| *o <= left))
                        }
                    }
                    _ => p(if zfo { 1 } else { 0 }).map(|rate| amount * rate / one),
                };
                known(out.zip(room).and_then(|(o, r)| (o < r).then_some(o)))
            }
            Alt::BancorV3 { eth } => Quote::Call((
                v.bancor_v3_info,
                IBancorV3Info::tradeOutputBySourceAmountCall {
                    source: mark(from, eth, !zfo), target: mark(to, eth, zfo), amount,
                }
                .abi_encode(),
            )),
            Alt::BancorV2 { path, .. } => Quote::Call((
                v.bancor_v2,
                IBancorV2::rateByPathCall { path: directed(path, zfo), amount }.abi_encode(),
            )),
        }
    }

    fn decode(&self, ret: &[u8]) -> Option<U256> {
        // Metric answers (amountIn, amountOut); it may fill less than asked.
        word(ret, matches!(self, Alt::Metric { .. }) as usize).filter(|o| !o.is_zero())
    }
}

fn directed(path: &[Address], forward: bool) -> Vec<Address> {
    if forward { path.to_vec() } else { path.iter().rev().copied().collect() }
}

fn v4_quote(v: &Venues, pool: &Pool, zfo: bool, amount: U256) -> Option<Call> {
    let params = V4Quote {
        poolKey: pool.key.clone()?,
        zeroForOne: zfo,
        exactAmount: u128_of(amount)?,
        hookData: Bytes::new(),
    };
    Some((v.v4_quoter, IV4Quoter::quoteExactInputSingleCall { params }.abi_encode()))
}

/// Output per input at a few sizes, for venues that are not priced from their own state.
#[derive(Clone, Debug, Default)]
pub struct Ladder {
    /// (input, output / input), ascending.
    pub nodes: Vec<(f64, f64)>,
    /// Rounded output of the probe trade these nodes belong to.
    probe: U256,
}

impl Ladder {
    fn rate(&self, x: f64) -> f64 {
        let n = &self.nodes;
        let i = n.partition_point(|&(p, _)| p < x);
        // Between two sizes, and below the smallest one, the rate is close to linear in the size.
        let (a, b) = match (i, n.len()) {
            (_, 0) => return 0.0,
            (_, 1) => return n[0].1,
            (0, _) => (n[0], n[1]),
            (i, len) if i < len => (n[i - 1], n[i]),
            (_, len) => return n[len - 1].1,
        };
        let r = a.1 + (b.1 - a.1) * (x - a.0) / (b.0 - a.0);
        r.min(a.1.max(b.1) * 1.001)
    }
    /// Past the largest size that was quoted nothing more is earned.
    pub fn out(&self, x: f64) -> f64 {
        let Some(&(last, _)) = self.nodes.last() else { return 0.0 };
        let x = x.min(last);
        x * self.rate(x)
    }
    /// `out(x) = a*x / (1 + c*x)` through the marginal rate and a mid-sized trade.
    pub fn curve(&self) -> Option<(f64, f64)> {
        let &(x, r) = self.nodes.get(self.nodes.len() / 2)?;
        let a = self.rate(0.0);
        (a > 0.0 && r > 0.0).then(|| (a, ((a / r - 1.0) / x).max(1e-60)))
    }
}

/// Sizes sampled on `Alt` venues, in ETH.
const LADDER_ETH: [f64; 5] = [0.02, 0.2, 1.5, 10.0, 60.0];
const PROBE_NODE: usize = 1;

pub struct Market {
    pub tokens: Vec<Token>,
    pub pools: Vec<Pool>,
    /// Value of one raw unit of each token, in wei; 0 when unknown.
    pub price: Vec<f64>,
    /// Indexed by pool, then by `zero_for_one`. Empty for pools priced from their state.
    pub ladders: Vec<[Ladder; 2]>,
    params: Vec<Vec<Option<U256>>>,
}

/// Keeps the ~22 leading bits, so interest accruing every second does not look like news.
fn rounded(x: U256) -> U256 {
    let drop = x.bit_len().saturating_sub(22);
    (x >> drop) << drop
}

impl Market {
    #[cfg(test)]
    pub fn for_test(symbols: &[&str], pools: Vec<Pool>) -> Market {
        let token = |(i, s): (usize, &&str)| Token {
            symbol: s.to_string(), addr: Address::with_last_byte(i as u8 + 1), core: true, alt_only: false,
        };
        let n = pools.len();
        Market {
            tokens: symbols.iter().enumerate().map(token).collect(),
            pools, price: vec![1.0; symbols.len()], ladders: vec![Default::default(); n], params: vec![Vec::new(); n],
        }
    }

    pub fn token(&self, symbol: &str) -> Option<usize> {
        self.tokens.iter().position(|t| t.symbol == symbol)
    }

    fn pair(&self, p: &Pool) -> [Address; 2] {
        [self.tokens[p.t0].addr, self.tokens[p.t1].addr]
    }

    fn ladder_input(&self, pool: usize, zfo: bool, node: usize) -> Option<U256> {
        let p = &self.pools[pool];
        let price = self.price[if zfo { p.t0 } else { p.t1 }];
        (price > 0.0).then(|| f64_to_u256(LADDER_ETH[node] * 1e18 / price)).filter(|x| !x.is_zero())
    }

    /// Reads all pools at one block. The HTTP node can trail the WSS node that announced the
    /// block, so an unknown block is retried briefly instead of silently reading an older state.
    pub async fn load_states(&mut self, rpc: &RpcClient, v: &Venues, tag: &str) -> Result<Vec<Option<State>>> {
        let mut light = Vec::new();
        let mut heavy = Vec::new();
        for (i, p) in self.pools.iter().enumerate() {
            match &p.kind {
                Kind::V2 => light.push((p.addr, IUniswapV2Pair::getReservesCall {}.abi_encode())),
                Kind::V3(_) | Kind::Cl => {
                    light.push((p.addr, keccak256("slot0()")[..4].to_vec()));
                    light.push((p.addr, IUniswapV3Pool::liquidityCall {}.abi_encode()));
                    if p.kind == Kind::Cl {
                        light.push((p.addr, IClPool::feeCall {}.abi_encode()));
                    }
                }
                Kind::V4 => {
                    light.push((v.v4_view, IStateView::getSlot0Call { id: p.id }.abi_encode()));
                    light.push((v.v4_view, IStateView::getLiquidityCall { id: p.id }.abi_encode()));
                }
                Kind::Alt(a) => {
                    let [t0, t1] = self.pair(p);
                    light.extend(a.params(v, t0));
                    for zfo in [false, true] {
                        // Values that need this block's parameters are worked out afterwards.
                        if let Some(Quote::Call(c)) = self.ladder_input(i, zfo, PROBE_NODE).map(|x| {
                            a.quote(v, p, [t0, t1], zfo, x, &self.params[i])
                        }) {
                            heavy.push(((i, zfo), c));
                        }
                    }
                }
            }
        }
        let mut attempt = 0;
        let light = loop {
            match multicall(rpc, light.clone(), tag, 700).await {
                Ok(r) => break r,
                Err(e) if attempt >= 5 => return Err(e),
                Err(_) => {
                    attempt += 1;
                    tokio::time::sleep(Duration::from_millis(120)).await;
                }
            }
        };
        let (keys, calls): (Vec<_>, Vec<_>) = heavy.into_iter().unzip();
        let probes = multicall(rpc, calls, tag, 80).await?;
        let mut probe: HashMap<(usize, bool), U256> = HashMap::new();
        for (key, ret) in keys.into_iter().zip(probes) {
            if let Some(o) = ret.and_then(|b| self.pools[key.0].alt()?.decode(&b)) {
                probe.insert(key, o);
            }
        }

        let mut it = light.into_iter();
        let mut next = || it.next().flatten();
        let mut out = Vec::with_capacity(self.pools.len());
        for i in 0..self.pools.len() {
            let p = &self.pools[i];
            let two = |a: Option<Vec<u8>>, b: Option<Vec<u8>>| -> Option<(U256, U256, i32)> {
                let a = a?;
                Some((word(&a, 0)?, word(&b?, 0)?, as_tick(word(&a, 1)?)))
            };
            let st = match &p.kind {
                Kind::V2 => next().and_then(|b| {
                    Some(State { a: word(&b, 0)?, b: word(&b, 1)?, tick: 0, fee: [p.fee; 2] })
                }),
                Kind::V3(_) => two(next(), next()).map(|(a, b, tick)| State { a, b, tick, fee: [p.fee; 2] }),
                Kind::Cl => {
                    let s = two(next(), next());
                    let fee = next().and_then(|b| word(&b, 0));
                    s.zip(fee).map(|((a, b, tick), f)| State { a, b, tick, fee: [f.as_limbs()[0] as u32; 2] })
                }
                Kind::V4 => {
                    let (slot, liq) = (next(), next());
                    let fees = slot.as_ref().and_then(|b| Some((word(b, 2)?, word(b, 3)?)));
                    two(slot, liq).zip(fees).map(|((a, b, tick), (protocol, lp))| {
                        let (protocol, lp) = (protocol.as_limbs()[0] as u32, lp.as_limbs()[0] as u32);
                        // Low 12 bits: zero-for-one; high 12 bits: one-for-zero.
                        let total = |x: u32| x + lp - (x as u64 * lp as u64 / 1_000_000) as u32;
                        State { a, b, tick, fee: [total(protocol >> 12), total(protocol & 0xfff)] }
                    })
                }
                Kind::Alt(a) => {
                    let [t0, t1] = self.pair(p);
                    let words: Vec<Option<U256>> = (0..a.params(v, t0).len())
                        .flat_map(|_| match next() {
                            // A struct result contributes all of its words.
                            Some(b) if b.len() >= 32 => (0..b.len() / 32).map(|k| word(&b, k)).collect(),
                            _ => vec![None],
                        })
                        .collect();
                    self.params[i] = words;
                    let side = |zfo: bool| {
                        probe.get(&(i, zfo)).copied().or_else(|| {
                            let x = self.ladder_input(i, zfo, PROBE_NODE)?;
                            match a.quote(v, p, [t0, t1], zfo, x, &self.params[i]) {
                                Quote::Known(o) => Some(o),
                                _ => None,
                            }
                        })
                    };
                    let (rev, fwd) = (side(false), side(true));
                    (rev.is_some() || fwd.is_some()).then(|| State {
                        a: rounded(fwd.unwrap_or_default()),
                        b: rounded(rev.unwrap_or_default()),
                        ..State::default()
                    })
                }
            };
            // Alt pools may legitimately work in one direction only.
            let live = |s: &State| p.alt().is_some() || (!s.a.is_zero() && !s.b.is_zero());
            out.push(st.filter(live));
        }
        Ok(out)
    }

    /// Re-samples the `Alt` pools whose probe trade now pays something different.
    pub async fn refresh_ladders(
        &mut self,
        rpc: &RpcClient,
        v: &Venues,
        states: &[Option<State>],
        tag: &str,
    ) -> Result<()> {
        let mut calls = Vec::new();
        let mut keys = Vec::new();
        for i in 0..self.pools.len() {
            let p = &self.pools[i];
            let Some(a) = p.alt() else { continue };
            for zfo in [false, true] {
                let probe = states[i].map_or(U256::ZERO, |s| if zfo { s.a } else { s.b });
                if probe.is_zero() {
                    self.ladders[i][zfo as usize] = Ladder::default();
                    continue;
                }
                let old = &self.ladders[i][zfo as usize];
                // Known-rate venues also have to notice a change in the room that is left.
                let limited = matches!(a, Alt::Psm { .. } | Alt::Arm { .. });
                if old.probe == probe && !old.nodes.is_empty() && !limited {
                    continue;
                }
                self.ladders[i][zfo as usize] = Ladder { nodes: Vec::new(), probe };
                for node in 0..LADDER_ETH.len() {
                    let Some(x) = self.ladder_input(i, zfo, node) else { continue };
                    match a.quote(v, p, self.pair(p), zfo, x, &self.params[i]) {
                        Quote::Known(o) => {
                            let x = u256_to_f64(x, 0);
                            self.ladders[i][zfo as usize].nodes.push((x, u256_to_f64(o, 0) / x));
                        }
                        Quote::Call(c) => {
                            calls.push(c);
                            keys.push((i, zfo, x));
                        }
                        Quote::Unavailable => {}
                    }
                }
            }
        }
        let res = multicall(rpc, calls, tag, 80).await?;
        for ((i, zfo, x), ret) in keys.into_iter().zip(res) {
            if let Some(o) = ret.and_then(|b| self.pools[i].alt()?.decode(&b)) {
                let x = u256_to_f64(x, 0);
                self.ladders[i][zfo as usize].nodes.push((x, u256_to_f64(o, 0) / x));
            }
        }
        for l in self.ladders.iter_mut().flatten() {
            // A venue that fills only part of a large order pays a rate that collapses with size;
            // cut there. A rate that improves with size is an error, not an opportunity.
            let mut best = f64::INFINITY;
            let keep = l.nodes.iter().take_while(|(_, r)| {
                let ok = *r <= best * 1.0005 && *r > 0.0;
                best = best.min(*r);
                ok
            });
            let n = keep.count();
            l.nodes.truncate(n);
        }
        Ok(())
    }

    /// Forces a fresh sample next block.
    pub fn forget_ladder(&mut self, pool: usize) {
        self.ladders[pool] = Default::default();
    }

    /// How to price one leg exactly: locally (`Ok`) or with an on-chain call (`Err`).
    pub fn exact(&self, v: &Venues, leg: Leg, state: Option<&State>, amount: U256) -> Quote {
        let p = &self.pools[leg.pool];
        let pair = self.pair(p);
        let Some(st) = state else { return Quote::Unavailable };
        match &p.kind {
            Kind::V2 => {
                let (i, o) = if leg.zero_for_one { (st.a, st.b) } else { (st.b, st.a) };
                let out = univ2_amount_out_ppm(amount, i, o, p.fee);
                if out.is_zero() { Quote::Unavailable } else { Quote::Known(out) }
            }
            Kind::V3(d) => Quote::Call((
                v.v3[*d].quoter,
                IQuoterV2::quoteExactInputSingleCall {
                    params: QuoteParams {
                        tokenIn: pair[!leg.zero_for_one as usize],
                        tokenOut: pair[leg.zero_for_one as usize],
                        amountIn: amount,
                        fee: U24::from(p.fee),
                        sqrtPriceLimitX96: U160::ZERO,
                    },
                }
                .abi_encode(),
            )),
            Kind::V4 => v4_quote(v, p, leg.zero_for_one, amount).map_or(Quote::Unavailable, Quote::Call),
            // Aero has no QuoterV2-style contract: the caller falls back to the local tick walk, and
            // the simulation of the whole transaction is the exact check.
            Kind::Cl => Quote::Unavailable,
            Kind::Alt(a) => a.quote(v, p, pair, leg.zero_for_one, amount, &self.params[leg.pool]),
        }
    }

    pub fn decode(&self, leg: Leg, ret: &[u8]) -> Option<U256> {
        match self.pools[leg.pool].alt() {
            Some(a) => a.decode(ret),
            None => word(ret, 0).filter(|o| !o.is_zero()),
        }
    }

    pub fn haircut(&self, leg: Leg, out: U256) -> U256 {
        self.pools[leg.pool].haircut(out)
    }

    /// Where the input of a pool has to be before its swap step; `None` = with the executor.
    fn payee(&self, v: &Venues, leg: Leg) -> Option<Address> {
        let p = &self.pools[leg.pool];
        match &p.kind {
            Kind::V2 => Some(p.addr),
            Kind::V3(d) if v.v3[*d].push => Some(v.v3[*d].router),
            Kind::V4 | Kind::Alt(Alt::V4Hook) => Some(v.universal_router),
            _ => None,
        }
    }

    /// Swap steps for a cycle, plus the leg each step belongs to (to blame the right pool when a
    /// simulation fails). Tokens go straight to whoever needs them next where that is possible.
    pub fn steps(&self, v: &Venues, executor: Address, legs: &[Leg], amounts: &[U256]) -> (Vec<CallStep>, Vec<usize>) {
        let mut b = Steps { steps: Vec::new(), leg: Vec::new() };
        let first = self.pair(&self.pools[legs[0].pool])[!legs[0].zero_for_one as usize];
        if let Some(to) = self.payee(v, legs[0]) {
            b.call(0, first, IERC20Meta::transferCall { to, amount: amounts[0] }.abi_encode());
        }
        let mut i = 0;
        while i < legs.len() {
            let leg = legs[i];
            let p = &self.pools[leg.pool];
            let pair = self.pair(p);
            let (t_in, t_out) = (pair[!leg.zero_for_one as usize], pair[leg.zero_for_one as usize]);
            let zfo = leg.zero_for_one;
            let (dx, dy) = (amounts[i], amounts[i + 1]);
            let next = legs.get(i + 1).and_then(|n| self.payee(v, *n));
            let to = next.unwrap_or(executor);
            // Set when the venue can only pay the executor, or pays ETH: the token still has to move.
            let mut stuck = false;
            // Whatever passes through the executor is spent as the fixed amount `dy` afterwards. A
            // pool that pays less than it quoted would have the difference taken from tokens the
            // executor already holds, which its profit check, made in the loan token only, does
            // not see. So such a step must pay `dy` in full. Where the next venue spends exactly
            // what it received there is nothing to protect, and the profit check is enough.
            let inner = i + 1 < legs.len();
            let min_out = if inner && next.is_none() { dy } else { U256::ZERO };
            let min_held = |native_out: bool| if inner || native_out { dy } else { U256::ZERO };
            match &p.kind {
                Kind::V2 => {
                    let (o0, o1) = if zfo { (U256::ZERO, dy) } else { (dy, U256::ZERO) };
                    b.call(i, p.addr, IUniswapV2Pair::swapCall { amount0Out: o0, amount1Out: o1, to, data: Bytes::new() }.abi_encode());
                }
                Kind::V3(d) if v.v3[*d].push => b.call(
                    i,
                    v.v3[*d].router,
                    ISwapRouter02::exactInputSingleCall {
                        params: ExactInputSingleParams {
                            tokenIn: t_in, tokenOut: t_out, fee: U24::from(p.fee), recipient: to,
                            amountIn: U256::ZERO,
                            amountOutMinimum: min_out,
                            sqrtPriceLimitX96: U160::ZERO,
                        },
                    }
                    .abi_encode(),
                ),
                Kind::V3(d) => {
                    b.approve(i, t_in, v.v3[*d].router, dx);
                    b.call(i, v.v3[*d].router, IClassicRouter::exactInputSingleCall {
                        params: ClassicSwap {
                            tokenIn: t_in, tokenOut: t_out, fee: U24::from(p.fee), recipient: to, deadline: U256::MAX,
                            amountIn: dx, amountOutMinimum: min_out, sqrtPriceLimitX96: U160::ZERO,
                        },
                    }.abi_encode());
                }
                Kind::Cl => {
                    b.approve(i, t_in, v.cl_router, dx);
                    b.call(i, v.cl_router, IClRouter::exactInputSingleCall {
                        params: ClSwap {
                            tokenIn: t_in, tokenOut: t_out, tickSpacing: i24(p.spacing), recipient: to, deadline: U256::MAX,
                            amountIn: dx, amountOutMinimum: min_out, sqrtPriceLimitX96: U160::ZERO,
                        },
                    }.abi_encode());
                }
                Kind::V4 | Kind::Alt(Alt::V4Hook) => {
                    // Consecutive V4 legs settle once, unless one side uses ETH and the other WETH.
                    let currency = |l: Leg, input: bool| {
                        self.pools[l.pool].key.as_ref().map(|k| if l.zero_for_one == input { k.currency0 } else { k.currency1 })
                    };
                    let mut end = i + 1;
                    while end < legs.len()
                        && self.pools[legs[end].pool].key.is_some()
                        && currency(legs[end - 1], false) == currency(legs[end], true)
                    {
                        end += 1;
                    }
                    let next = legs.get(end).and_then(|n| self.payee(v, *n));
                    let min_out = if end < legs.len() && next.is_none() { amounts[end] } else { U256::ZERO };
                    b.v4(i, v.universal_router, &self.pools, &legs[i..end], next.unwrap_or(executor), min_out);
                    i = end;
                    continue;
                }
                Kind::Alt(a) => match a {
                    Alt::Curve { pool, i: ci, j: cj, style, eth } => {
                        let (ci, cj) = if zfo { (*ci, *cj) } else { (*cj, *ci) };
                        let min_dy = min_held(eth[zfo as usize]);
                        let data = match style {
                            CurveStyle::Stable => ICurveStable::exchangeCall { i: ci.into(), j: cj.into(), dx, min_dy }.abi_encode(),
                            CurveStyle::Underlying => ICurveStable::exchange_underlyingCall { i: ci.into(), j: cj.into(), dx, min_dy }.abi_encode(),
                            CurveStyle::Crypto => ICurveCrypto::exchangeCall { i: U256::from(ci), j: U256::from(cj), dx, min_dy }.abi_encode(),
                        };
                        b.pay(i, t_in, eth[!zfo as usize], *pool, dx, data);
                        b.wrap(i, eth[zfo as usize], dy);
                        stuck = true;
                    }
                    Alt::Fluid { dex, eth } => {
                        let native_out = eth[zfo as usize];
                        let to = if native_out { executor } else { to };
                        let data = IFluidDex::swapInCall { swap0to1: zfo, amountIn: dx, amountOutMin: if native_out { dy } else { min_out }, to }.abi_encode();
                        b.pay(i, t_in, eth[!zfo as usize], *dex, dx, data);
                        b.wrap(i, native_out, dy);
                        stuck = native_out;
                    }
                    Alt::Metric { pool } => {
                        let data = IMetricRouter::exactInputSingleCall {
                            params: MetricSwap {
                                pool: *pool, tokenIn: t_in, tokenOut: t_out, zeroForOne: zfo,
                                amountIn: u128_of(dx).unwrap_or(0), amountOutMinimum: u128_of(min_out).unwrap_or(u128::MAX), recipient: to, deadline: U256::MAX,
                                priceLimitX64: if zfo { 0 } else { u128::MAX }, extensionData: Bytes::new(),
                            },
                        };
                        b.pay(i, t_in, false, v.metric_router, dx, data.abi_encode());
                    }
                    Alt::Psm { psm, .. } => b.pay(i, t_in, false, *psm, dx, if zfo {
                        IPsm::sellGemCall { usr: to, gemAmt: dx }.abi_encode()
                    } else {
                        IPsm::buyGemCall { usr: to, gemAmt: dy }.abi_encode()
                    }),
                    Alt::DaiUsds => b.pay(i, t_in, false, v.dai_usds, dx, if zfo {
                        IDaiUsds::daiToUsdsCall { usr: to, wad: dx }.abi_encode()
                    } else {
                        IDaiUsds::usdsToDaiCall { usr: to, wad: dx }.abi_encode()
                    }),
                    Alt::WstEth { token } => {
                        if zfo {
                            b.pay(i, t_in, false, *token, dx, IWstEth::wrapCall { amount: dx }.abi_encode());
                        } else {
                            b.call(i, *token, IWstEth::unwrapCall { amount: dx }.abi_encode());
                        }
                        stuck = true;
                    }
                    Alt::Vault { vault, .. } => {
                        if zfo {
                            b.pay(i, t_in, false, *vault, dx, IVault4626::depositCall { assets: dx, receiver: to }.abi_encode());
                        } else {
                            b.call(i, *vault, IVault4626::redeemCall { shares: dx, receiver: to, owner: executor }.abi_encode());
                        }
                    }
                    Alt::RocketBurn { token } => {
                        b.call(i, *token, IRocketEth::burnCall { amount: dx }.abi_encode());
                        b.wrap(i, true, dy);
                        stuck = true;
                    }
                    Alt::Arm { .. } => {
                        let data = IArm::swapExactTokensForTokensCall { inToken: t_in, outToken: t_out, amountIn: dx, amountOutMin: min_out, to };
                        b.pay(i, t_in, false, v.lido_arm, dx, data.abi_encode());
                    }
                    Alt::BancorV3 { eth } => {
                        let native_out = eth[zfo as usize];
                        let mark = |t, e| if e { ETH_MARK } else { t };
                        let data = IBancorV3::tradeBySourceAmountCall {
                            source: mark(t_in, eth[!zfo as usize]), target: mark(t_out, native_out), amount: dx,
                            minReturn: if native_out { dy } else { min_out.max(U256::from(1u64)) }, deadline: U256::MAX, beneficiary: if native_out { executor } else { to },
                        };
                        b.pay(i, t_in, eth[!zfo as usize], v.bancor_v3, dx, data.abi_encode());
                        b.wrap(i, native_out, dy);
                        stuck = native_out;
                    }
                    Alt::BancorV2 { path, eth } => {
                        let native_out = eth[zfo as usize];
                        let data = IBancorV2::convertByPathCall {
                            path: directed(path, zfo), amount: dx, minReturn: if native_out { dy } else { min_out.max(U256::from(1u64)) },
                            beneficiary: if native_out { executor } else { to }, affiliate: Address::ZERO, affiliateFee: U256::ZERO,
                        };
                        b.pay(i, t_in, eth[!zfo as usize], v.bancor_v2, dx, data.abi_encode());
                        b.wrap(i, native_out, dy);
                        stuck = native_out;
                    }
                    Alt::V4Hook => unreachable!("handled with V4"),
                },
            }
            if let (true, Some(to)) = (stuck, next) {
                b.call(i, t_out, IERC20Meta::transferCall { to, amount: dy }.abi_encode());
            }
            i += 1;
        }
        (b.steps, b.leg)
    }
}

/// Uniswap V3 swap of whatever has been sent to SwapRouter02, preceded by that transfer.
pub fn convert_steps(v: &Venues, token: Address, fee: u32, amount: U256, min_out: U256, to: Address) -> Vec<CallStep> {
    let mut b = Steps { steps: Vec::new(), leg: Vec::new() };
    let router = v.v3_router();
    b.call(0, token, IERC20Meta::transferCall { to: router, amount }.abi_encode());
    b.call(0, router, ISwapRouter02::exactInputSingleCall {
        params: ExactInputSingleParams {
            tokenIn: token, tokenOut: WETH, fee: U24::from(fee), recipient: to, amountIn: U256::ZERO,
            amountOutMinimum: min_out, sqrtPriceLimitX96: U160::ZERO,
        },
    }.abi_encode());
    b.call(0, WETH, IWethSwap::withdrawCall { wad: min_out }.abi_encode());
    b.steps
}

pub fn convert_quote(v: &Venues, token: Address, fee: u32, amount: U256) -> Call {
    let params = QuoteParams { tokenIn: token, tokenOut: WETH, amountIn: amount, fee: U24::from(fee), sqrtPriceLimitX96: U160::ZERO };
    (v.v3[0].quoter, IQuoterV2::quoteExactInputSingleCall { params }.abi_encode())
}

struct Steps {
    steps: Vec<CallStep>,
    leg: Vec<usize>,
}

impl Steps {
    fn push(&mut self, leg: usize, target: Address, value: U256, data: Vec<u8>) {
        self.steps.push(CallStep { target, value, data: Bytes::from(data) });
        self.leg.push(leg);
    }
    fn call(&mut self, leg: usize, target: Address, data: Vec<u8>) {
        self.push(leg, target, U256::ZERO, data);
    }
    fn approve(&mut self, leg: usize, token: Address, spender: Address, amount: U256) {
        self.call(leg, token, IERC20Meta::approveCall { spender, amount }.abi_encode());
    }
    /// Calls a venue that takes its input itself: an approved token, or ETH sent along.
    fn pay(&mut self, leg: usize, token: Address, native: bool, target: Address, amount: U256, data: Vec<u8>) {
        if native {
            self.call(leg, WETH, IWethSwap::withdrawCall { wad: amount }.abi_encode());
            self.push(leg, target, amount, data);
        } else {
            self.approve(leg, token, target, amount);
            self.call(leg, target, data);
        }
    }
    fn wrap(&mut self, leg: usize, native: bool, amount: U256) {
        if native {
            self.push(leg, WETH, amount, IWethSwap::depositCall {}.abi_encode());
        }
    }
    /// V4 legs through the Universal Router, which already holds the input.
    fn v4(&mut self, leg: usize, router: Address, pools: &[Pool], legs: &[Leg], to: Address, min_out: U256) {
        const UNWRAP_WETH: u8 = 0x0c;
        const WRAP_ETH: u8 = 0x0b;
        const V4_SWAP: u8 = 0x10;
        const SETTLE: u8 = 0x0b;
        const SWAP_EXACT_IN_SINGLE: u8 = 0x06;
        const TAKE: u8 = 0x0e;
        let key = |l: &Leg| pools[l.pool].key.clone().expect("V4 pool without key");
        let (first, last) = (key(&legs[0]), key(&legs[legs.len() - 1]));
        let c_in = if legs[0].zero_for_one { first.currency0 } else { first.currency1 };
        let c_out = if legs[legs.len() - 1].zero_for_one { last.currency1 } else { last.currency0 };
        let mut commands = Vec::new();
        let mut inputs: Vec<Bytes> = Vec::new();
        if c_in.is_zero() {
            commands.push(UNWRAP_WETH);
            inputs.push((ROUTER_SELF, U256::ZERO).abi_encode_params().into());
        }
        let mut actions = vec![SETTLE];
        let mut params: Vec<Bytes> = vec![(c_in, WHOLE_BALANCE, false).abi_encode_params().into()];
        for (n, l) in legs.iter().enumerate() {
            actions.push(SWAP_EXACT_IN_SINGLE);
            // Counted after the hook took its share, so a hook cannot quote one amount and pay another.
            let min = if n + 1 == legs.len() { u128_of(min_out).unwrap_or(u128::MAX) } else { 0 };
            // amountIn 0 spends the credit left by the previous action.
            let swap = V4Swap { poolKey: key(l), zeroForOne: l.zero_for_one, amountIn: 0, amountOutMinimum: min, hookData: Bytes::new() };
            params.push(swap.abi_encode().into());
        }
        actions.push(TAKE);
        let taker = if c_out.is_zero() { ROUTER_SELF } else { to };
        params.push((c_out, taker, U256::ZERO).abi_encode_params().into());
        commands.push(V4_SWAP);
        inputs.push((Bytes::from(actions), params).abi_encode_params().into());
        if c_out.is_zero() {
            commands.push(WRAP_ETH);
            inputs.push((to, WHOLE_BALANCE).abi_encode_params().into());
        }
        self.call(leg, router, IUniversalRouter::executeCall { commands: commands.into(), inputs }.abi_encode());
    }
}

pub fn f64_to_u256(v: f64) -> U256 {
    if !v.is_finite() || v < 1.0 {
        return U256::ZERO;
    }
    U256::from_str_radix(&format!("{:.0}", v.floor()), 10).unwrap_or(U256::ZERO)
}

// ---------------------------------------------------------------------------------------------
// Ticks
// ---------------------------------------------------------------------------------------------

/// Initialised ticks of a concentrated-liquidity pool, ascending, with the sqrt price range they
/// were read for.
#[derive(Clone, Debug, Default)]
pub struct Ticks {
    /// (tick, sqrt price, net liquidity)
    pub ticks: Vec<(i32, f64, f64)>,
    pub lo: f64,
    pub hi: f64,
    pub loaded_at: u64,
}

pub fn sqrt_at_tick(tick: i32) -> f64 {
    1.0001f64.powf(tick as f64 / 2.0)
}

pub fn sqrt_price(state: &State) -> f64 {
    u256_to_f64(state.a, 0) / 2f64.powi(96)
}

/// Output of a concentrated-liquidity swap, crossing ticks. Input that would push the price past
/// the loaded range earns nothing, so a pool is never credited with liquidity nobody has seen.
pub fn tick_walk(state: &State, t: &Ticks, amount_in: f64, zero_for_one: bool) -> f64 {
    if t.hi <= 0.0 {
        return 0.0; // liquidity not loaded
    }
    let mut s = sqrt_price(state);
    let mut liq = u256_to_f64(state.b, 0);
    let mut left = amount_in * (1.0 - state.fee[zero_for_one as usize] as f64 / 1e6);
    let mut out = 0.0;
    // First tick still ahead in the direction of travel. The pool's own tick decides, not the
    // price: a price resting exactly on a tick may or may not have crossed it already.
    let split = t.ticks.partition_point(|&(i, _, _)| i <= state.tick);
    let mut i = if zero_for_one { split as isize - 1 } else { split as isize };
    loop {
        let tick = (i >= 0).then(|| t.ticks.get(i as usize)).flatten().copied();
        let end = match tick {
            Some((_, p, _)) => p,
            None if zero_for_one => t.lo,
            None => t.hi,
        };
        if zero_for_one {
            let need = (liq * (1.0 / end - 1.0 / s)).max(0.0);
            if left < need {
                let next = liq / (liq / s + left);
                return out + liq * (s - next);
            }
            out += (liq * (s - end)).max(0.0);
            left -= need;
        } else {
            let need = (liq * (end - s)).max(0.0);
            if left < need {
                let next = s + left / liq;
                return out + liq * (1.0 / s - 1.0 / next);
            }
            out += (liq * (1.0 / s - 1.0 / end)).max(0.0);
            left -= need;
        }
        let Some((_, p, net)) = tick else { return out };
        s = p;
        liq = (if zero_for_one { liq - net } else { liq + net }).max(0.0);
        i += if zero_for_one { -1 } else { 1 };
    }
}

fn word_of(tick: i32, spacing: i32) -> i32 {
    tick.div_euclid(spacing) >> 8
}

/// Reads tick liquidity for pools that have none yet, whose price left the loaded range, or
/// whose turn it is. Each pool gets the bitmap word around the price and one on either side.
pub async fn refresh_ticks(
    rpc: &RpcClient,
    v: &Venues,
    m: &Market,
    states: &[Option<State>],
    ticks: &mut [Ticks],
    block: u64,
    every: u64,
    tag: &str,
) -> Result<()> {
    let mut plan = Vec::new();
    for (i, p) in m.pools.iter().enumerate() {
        let (true, Some(st)) = (p.has_ticks(), &states[i]) else { continue };
        let s = sqrt_price(st);
        let t = &ticks[i];
        let inside = s > t.lo * 1.0005 && s < t.hi * 0.9995;
        // Spread the periodic refresh evenly over the blocks.
        let due = block >= t.loaded_at + every || (block + i as u64) % every == 0;
        if t.hi > 0.0 && inside && !due {
            continue;
        }
        plan.push((i, word_of(st.tick, p.spacing)));
    }
    if plan.is_empty() {
        return Ok(());
    }
    // Uniswap's lens reads V3 and its close forks in one go; Aero and V4 need two rounds.
    let mut calls = Vec::new();
    for &(i, w) in &plan {
        let p = &m.pools[i];
        for w in [w - 1, w, w + 1] {
            let w = w as i16;
            calls.push(match p.kind {
                Kind::V3(_) => (v.tick_lens, crate::abi::ITickLens::getPopulatedTicksInWordCall { pool: p.addr, tickBitmapIndex: w }.abi_encode()),
                Kind::Cl => (p.addr, IClPool::tickBitmapCall { word: w }.abi_encode()),
                _ => (v.v4_view, IStateView::getTickBitmapCall { id: p.id, word: w }.abi_encode()),
            });
        }
    }
    let res = multicall(rpc, calls, tag, 60).await?;
    let mut lists: Vec<Option<Vec<(i32, f64)>>> = Vec::with_capacity(plan.len());
    let mut calls = Vec::new();
    let mut owner = Vec::new();
    for (k, (&(i, w), r)) in plan.iter().zip(res.chunks(3)).enumerate() {
        let p = &m.pools[i];
        if let Kind::V3(_) = p.kind {
            let words: Option<Vec<_>> = r
                .iter()
                .map(|b| crate::abi::ITickLens::getPopulatedTicksInWordCall::abi_decode_returns(b.as_ref()?).ok())
                .collect();
            lists.push(words.map(|w| {
                w.into_iter().flatten().map(|t| (t.tick.as_i32(), t.liquidityNet as f64)).collect()
            }));
            continue;
        }
        let words: Option<Vec<U256>> = r.iter().map(|b| word(b.as_ref()?, 0)).collect();
        for (n, bits) in words.iter().flatten().enumerate() {
            for bit in (0..256).filter(|b| bits.bit(*b)) {
                let tick = ((w - 1 + n as i32) * 256 + bit as i32) * p.spacing;
                calls.push(match p.kind {
                    Kind::Cl => (p.addr, IClPool::ticksCall { tick: i24(tick) }.abi_encode()),
                    _ => (v.v4_view, IStateView::getTickLiquidityCall { id: p.id, tick: i24(tick) }.abi_encode()),
                });
                owner.push((k, tick));
            }
        }
        lists.push(words.map(|_| Vec::new()));
    }
    for ((k, tick), r) in owner.into_iter().zip(multicall(rpc, calls, tag, 400).await?) {
        match r.as_ref().and_then(|b| word(b, 1)) {
            Some(net) => {
                if let Some(l) = &mut lists[k] {
                    l.push((tick, signed128(net)));
                }
            }
            None => lists[k] = None,
        }
    }
    let mut failed = 0;
    for ((i, w), list) in plan.into_iter().zip(lists) {
        let Some(list) = list else {
            // Unknown liquidity counts as none: the pool sits out until the next refresh.
            failed += 1;
            ticks[i] = Ticks::default();
            continue;
        };
        let spacing = m.pools[i].spacing;
        let mut t: Vec<(i32, f64, f64)> = list.into_iter().map(|(t, n)| (t, sqrt_at_tick(t), n)).collect();
        t.sort_by_key(|x| x.0);
        ticks[i] = Ticks {
            ticks: t,
            lo: sqrt_at_tick(((w - 1) as i64 * 256 * spacing as i64).max(-887_272) as i32),
            hi: sqrt_at_tick(((w + 2) as i64 * 256 * spacing as i64).min(887_272) as i32),
            loaded_at: block,
        };
    }
    if failed > 0 {
        eprintln!("[warn] {failed} 个池子的流动性读取失败，本轮不参与");
    }
    Ok(())
}

/// A sign-extended int128 word as f64.
fn signed128(w: U256) -> f64 {
    let l = w.as_limbs();
    ((l[1] as u128) << 64 | l[0] as u128) as i128 as f64
}

// ---------------------------------------------------------------------------------------------
// Discovery
// ---------------------------------------------------------------------------------------------

pub struct DiscoverOptions<'a> {
    pub tokens_file: Option<&'a str>,
    pub long_tail: bool,
    pub min_depth_eth: f64,
    pub max_pools: usize,
    /// Venue names, as printed in the startup line, to leave out.
    pub skip: &'a [String],
    /// Set to look only at these V4 pools and at whatever else their tokens trade in.
    pub hooks: Option<HookScope<'a>>,
}

#[derive(Clone, Copy)]
pub struct HookScope<'a> {
    pub keys: &'a [PoolKey],
    /// Only the common venues, to add a few pools to a market that is already running.
    pub quick: bool,
}

fn load_tokens(o: &DiscoverOptions) -> Result<Vec<Token>> {
    let mut tokens = vec![Token { symbol: "WETH".into(), addr: WETH, core: true, alt_only: false }];
    if let Some(path) = o.tokens_file {
        let text = std::fs::read_to_string(path).with_context(|| format!("read {path}"))?;
        let list: Vec<Value> = serde_json::from_str(&text).with_context(|| format!("parse {path}"))?;
        for t in &list {
            let addr = t["address"].as_str().and_then(|s| Address::from_str(s).ok())
                .ok_or_else(|| anyhow!("token without a valid address: {t}"))?;
            let symbol = t["symbol"].as_str().unwrap_or("?").to_string();
            tokens.push(Token { alt_only: symbol == "stETH", symbol, addr, core: true });
        }
    } else {
        tokens.extend(CORE.iter().map(|(s, a, alt)| Token { symbol: s.to_string(), addr: *a, core: true, alt_only: *alt }));
        if o.long_tail {
            for line in LONG_TAIL.lines().filter(|l| !l.starts_with('#')) {
                if let Some((s, a)) = line.split_once(' ') {
                    let addr = Address::from_str(a.trim()).with_context(|| format!("token list: {line}"))?;
                    tokens.push(Token { symbol: s.into(), addr, core: false, alt_only: false });
                }
            }
        }
    }
    let mut seen = HashSet::new();
    tokens.retain(|t| seen.insert(t.addr));
    Ok(tokens)
}

/// Tick spacing that Uniswap's interface gives a custom fee.
fn ui_spacing(fee: u32) -> i32 {
    ((fee as f64 / 50.0).round() as i32).max(1)
}

pub fn v4_id(key: &PoolKey) -> B256 {
    keccak256(key.abi_encode())
}

/// Finds every pool worth watching and prices all tokens.
pub async fn discover(rpc: &RpcClient, v: &Venues, o: &DiscoverOptions<'_>) -> Result<Market> {
    let mut tokens = load_tokens(o)?;
    let quick = o.hooks.is_some_and(|h| h.quick);
    if let Some(h) = &o.hooks {
        scope_tokens(rpc, &mut tokens, h).await?;
    }
    // Drops anything that is not a contract with `decimals()`, e.g. a mistyped address.
    let calls = tokens.iter().map(|t| (t.addr, IERC20Meta::decimalsCall {}.abi_encode())).collect();
    let answers = multicall(rpc, calls, "latest", 400).await?;
    let mut ok = answers.iter();
    tokens.retain(|t| ok.next().is_some_and(|b| b.as_ref().is_some_and(|b| b.len() >= 32)) || t.addr == WETH);

    let index: HashMap<Address, usize> = tokens.iter().enumerate().map(|(i, t)| (t.addr, i)).collect();
    let sym = |s: &str| tokens.iter().position(|t| t.core && t.symbol == s);
    let hubs: Vec<usize> = ["WETH", "USDC", "USDT"].iter().filter_map(|s| sym(s)).collect();
    let pegged: Vec<Vec<usize>> = PEGGED.iter().map(|g| g.iter().filter_map(|s| sym(s)).collect()).collect();
    let mut pairs = Vec::new(); // (lower address, higher address, both core)
    for i in 0..tokens.len() {
        for j in i + 1..tokens.len() {
            let both = tokens[i].core && tokens[j].core;
            if tokens[i].alt_only || tokens[j].alt_only || !(both || hubs.contains(&i) || hubs.contains(&j)) {
                continue;
            }
            pairs.push(if tokens[i].addr < tokens[j].addr { (i, j, both) } else { (j, i, both) });
        }
    }

    let mut calls: Vec<Call> = Vec::new();
    let mut make: Vec<Box<dyn Fn(&[u8]) -> Option<Pool> + Send>> = Vec::new();
    let plain = |kind: Kind, label: String, fee: u32, spacing: i32, t0: usize, t1: usize| {
        Box::new(move |b: &[u8]| {
            let addr = as_address(word(b, 0)?);
            (!addr.is_zero()).then(|| Pool {
                kind: kind.clone(), label: label.clone(), addr, id: B256::ZERO, key: None, fee, spacing, t0, t1,
            })
        }) as Box<dyn Fn(&[u8]) -> Option<Pool> + Send>
    };
    let cl_spacings: Vec<i32> = match rpc.eth_call_raw(None, v.cl_factory, &IClFactory::tickSpacingsCall {}.abi_encode()).await {
        Ok(b) => IClFactory::tickSpacingsCall::abi_decode_returns(&b).map(|l| l.iter().map(|s| s.as_i32()).collect()).unwrap_or_default(),
        Err(_) => Vec::new(),
    };
    for &(i, j, both) in &pairs {
        let (a, b) = (tokens[i].addr, tokens[j].addr);
        for &(name, factory, fee) in &v.v2 {
            calls.push((factory, IUniswapV2Factory::getPairCall { a, b }.abi_encode()));
            make.push(plain(Kind::V2, name.into(), fee, 0, i, j));
        }
        for (d, f) in v.v3.iter().enumerate() {
            if !both && d > 0 {
                continue;
            }
            for fee in f.fees {
                let spacing = match fee { 100 => 1, 500 => 10, 2500 => 50, 3000 => 60, _ => 200 };
                calls.push((f.factory, IUniswapV3Factory::getPoolCall { a, b, fee: U24::from(fee) }.abi_encode()));
                make.push(plain(Kind::V3(d), format!("{}-{fee}", f.name), fee, spacing, i, j));
            }
        }
        for &s in cl_spacings.iter().filter(|_| both) {
            calls.push((v.cl_factory, IClFactory::getPoolCall { a, b, tickSpacing: i24(s) }.abi_encode()));
            make.push(plain(Kind::Cl, format!("aero-{s}"), 0, s, i, j));
        }
    }
    let mut pools: Vec<Pool> = multicall(rpc, calls, "latest", 400).await?
        .iter().zip(&make).filter_map(|(r, f)| f(r.as_ref()?)).collect();

    pools.extend(discover_v4(rpc, v, &tokens, &index, &pairs, &pegged, o.hooks).await?);
    let core: Vec<usize> = (0..tokens.len()).filter(|&i| tokens[i].core && !quick).collect();
    if !quick {
        pools.extend(discover_curve(rpc, v, &tokens, &core).await.unwrap_or_else(|e| skipped("Curve", e)));
        pools.extend(discover_fluid(rpc, v, &index).await.unwrap_or_else(|e| skipped("Fluid", e)));
        pools.extend(discover_metric(rpc, v, &index).await.unwrap_or_else(|e| skipped("Metric", e)));
        pools.extend(discover_special(rpc, v, &tokens, &sym).await.unwrap_or_else(|e| skipped("固定汇率兑换", e)));
        pools.extend(discover_bancor(rpc, v, &tokens, &core, &sym).await.unwrap_or_else(|e| skipped("Bancor", e)));
    }
    pools.retain(|p| !o.skip.iter().any(|s| p.label.split('-').next() == Some(s.as_str())));
    if o.hooks.is_some() {
        // Most new tokens trade in one pool only. Leaving them out here saves thousands of quotes.
        let mut keep: Vec<usize> = (0..pools.len()).collect();
        drop_dead_ends(&pools, &mut keep, tokens.len());
        let works = vet_hooks(rpc, v, &pools, &keep).await;
        keep.retain(|i| works.contains(i));
        drop_dead_ends(&pools, &mut keep, tokens.len());
        pools = keep.into_iter().map(|i| pools[i].clone()).collect();
    }
    if pools.is_empty() {
        return Err(anyhow!("一个池子都没找到，请确认 RPC_HTTP_URL 是以太坊主网节点"));
    }

    let n = pools.len();
    let mut m = Market {
        price: vec![0.0; tokens.len()], tokens, pools, ladders: vec![Default::default(); n], params: vec![Vec::new(); n],
    };
    let states = m.load_states(rpc, v, "latest").await?;
    m.price_tokens(&states);
    // Now that sizes are known, the other venues can answer. Some tokens trade nowhere else, so
    // their answers price those tokens, which lets the next venue answer, and so on.
    let mut states = m.load_states(rpc, v, "latest").await?;
    for _ in 0..3 {
        if !m.price_from_probes(&states) {
            break;
        }
        states = m.load_states(rpc, v, "latest").await?;
    }
    m.refresh_ladders(rpc, v, &states, "latest").await?;
    m.prune(&states, o);
    Ok(m)
}

fn skipped(name: &str, e: anyhow::Error) -> Vec<Pool> {
    eprintln!("[warn] {name} 的池子没有读到，这次不包含: {e:#}");
    Vec::new()
}

impl Market {
    /// Value a 1% price move absorbs, in ETH.
    fn depth_eth(&self, i: usize, st: &State) -> f64 {
        let p = &self.pools[i];
        let (p0, p1) = (self.price[p.t0], self.price[p.t1]);
        let (r0, r1) = match p.kind {
            Kind::V2 => (u256_to_f64(st.a, 0), u256_to_f64(st.b, 0)),
            _ => {
                let (s, l) = (sqrt_price(st), u256_to_f64(st.b, 0));
                (l / s, l * s)
            }
        };
        0.005 * (r0 * p0).max(r1 * p1) / 1e18
    }

    /// Prices drift; tokens that cannot be priced right now keep their last price.
    pub fn refresh_prices(&mut self, states: &[Option<State>]) {
        let old = self.price.clone();
        self.price_tokens(states);
        for (new, old) in self.price.iter_mut().zip(old) {
            if *new == 0.0 {
                *new = old;
            }
        }
    }

    /// Prices tokens that only trade on the `Alt` venues from what those pay for a small trade.
    fn price_from_probes(&mut self, states: &[Option<State>]) -> bool {
        let mut any = false;
        for (p, st) in self.pools.iter().zip(states) {
            let (Some(st), true) = (st, p.alt().is_some()) else { continue };
            for (from, to, out) in [(p.t0, p.t1, st.a), (p.t1, p.t0, st.b)] {
                if self.price[from] > 0.0 && self.price[to] == 0.0 && !out.is_zero() {
                    self.price[to] = LADDER_ETH[PROBE_NODE] * 1e18 / u256_to_f64(out, 0);
                    any = true;
                }
            }
        }
        any
    }

    /// Prices tokens outwards from WETH, each through the deepest pool that reaches it.
    fn price_tokens(&mut self, states: &[Option<State>]) {
        self.price.fill(0.0);
        self.price[0] = 1.0;
        for _ in 0..4 {
            let mut best: HashMap<usize, (f64, f64)> = HashMap::new();
            for (i, p) in self.pools.iter().enumerate() {
                let (Some(st), None) = (&states[i], p.alt()) else { continue };
                let known0 = self.price[p.t0] > 0.0;
                if known0 == (self.price[p.t1] > 0.0) {
                    continue;
                }
                let depth = self.depth_eth(i, st);
                // token1 per token0
                let mid = match p.kind {
                    Kind::V2 => u256_to_f64(st.b, 0) / u256_to_f64(st.a, 0),
                    _ => sqrt_price(st).powi(2),
                };
                let (t, price) = if known0 { (p.t1, self.price[p.t0] / mid) } else { (p.t0, self.price[p.t1] * mid) };
                if depth >= 0.02 && price.is_finite() && best.get(&t).is_none_or(|b| depth > b.0) {
                    best.insert(t, (depth, price));
                }
            }
            if best.is_empty() {
                break;
            }
            for (t, (_, p)) in best {
                self.price[t] = p;
            }
        }
        // Tokens that only trade on the other venues: the wrapped forms of tokens priced above.
        for p in &self.pools {
            let rate = match p.alt() {
                Some(Alt::WstEth { .. }) => 1.2,
                Some(Alt::Vault { .. }) => 1.1,
                Some(Alt::DaiUsds) => 1.0,
                _ => continue,
            };
            // Good enough to choose sample sizes; never used as a trading price.
            if self.price[p.t0] == 0.0 && self.price[p.t1] > 0.0 {
                self.price[p.t0] = self.price[p.t1] / rate;
            } else if self.price[p.t1] == 0.0 && self.price[p.t0] > 0.0 {
                self.price[p.t1] = self.price[p.t0] * rate;
            }
        }
    }

    /// Drops empty and tiny pools, then dead ends: a token with one pool cannot be in a cycle.
    fn prune(&mut self, states: &[Option<State>], o: &DiscoverOptions) {
        let mut keep: Vec<(f64, usize)> = Vec::new();
        for (i, p) in self.pools.iter().enumerate() {
            let depth = match p.alt() {
                // Drained pools still answer, but at a hopeless rate.
                Some(_) if [(p.t1, p.t0), (p.t0, p.t1)].iter().zip(&self.ladders[i]).any(|((from, to), l)| {
                    l.nodes.len() >= 2 && l.nodes[0].1 * self.price[*to] > 0.5 * self.price[*from]
                }) => f64::INFINITY,
                Some(_) => continue,
                None => states[i].as_ref().map_or(0.0, |st| self.depth_eth(i, st)),
            };
            if depth >= o.min_depth_eth {
                keep.push((depth, i));
            }
        }
        keep.sort_by(|a, b| b.0.total_cmp(&a.0));
        keep.truncate(o.max_pools);
        let mut keep: Vec<usize> = keep.into_iter().map(|k| k.1).collect();
        drop_dead_ends(&self.pools, &mut keep, self.tokens.len());
        keep.sort_unstable();
        self.pools = keep.iter().map(|&i| self.pools[i].clone()).collect();
        self.ladders = keep.iter().map(|&i| self.ladders[i].clone()).collect();
        self.params = keep.iter().map(|&i| self.params[i].clone()).collect();
    }

    /// Adds what another discovery found. Existing pools and tokens keep their numbers.
    /// Returns the numbers of the added pools.
    pub fn absorb(&mut self, other: Market) -> Vec<usize> {
        let mut at: HashMap<Address, usize> = self.tokens.iter().enumerate().map(|(i, t)| (t.addr, i)).collect();
        let mut map = Vec::with_capacity(other.tokens.len());
        for (t, price) in other.tokens.into_iter().zip(&other.price) {
            let i = *at.entry(t.addr).or_insert_with(|| {
                self.tokens.push(t);
                self.price.push(0.0);
                self.tokens.len() - 1
            });
            if self.price[i] == 0.0 {
                self.price[i] = *price;
            }
            map.push(i);
        }
        let mut known: HashSet<(Address, B256)> = self.pools.iter().map(|p| (p.addr, p.id)).collect();
        let mut added = Vec::new();
        for ((mut p, l), params) in other.pools.into_iter().zip(other.ladders).zip(other.params) {
            if known.insert((p.addr, p.id)) {
                (p.t0, p.t1) = (map[p.t0], map[p.t1]);
                added.push(self.pools.len());
                self.pools.push(p);
                self.ladders.push(l);
                self.params.push(params);
            }
        }
        added
    }

    /// "v3 210, v4 180, curve 45, ..." for the startup line.
    pub fn summary(&self) -> String {
        let mut count: Vec<(String, usize)> = Vec::new();
        for p in &self.pools {
            let name = p.label.split('-').next().unwrap_or("?").to_string();
            match count.iter_mut().find(|c| c.0 == name) {
                Some(c) => c.1 += 1,
                None => count.push((name, 1)),
            }
        }
        count.sort_by(|a, b| b.1.cmp(&a.1));
        count.iter().map(|(n, c)| format!("{n} {c}")).collect::<Vec<_>>().join("，")
    }
}

/// Removes pools of tokens that have no second pool: they cannot be part of a cycle.
fn drop_dead_ends(pools: &[Pool], keep: &mut Vec<usize>, tokens: usize) {
    loop {
        let mut degree = vec![0; tokens];
        for &i in keep.iter() {
            degree[pools[i].t0] += 1;
            degree[pools[i].t1] += 1;
        }
        let before = keep.len();
        keep.retain(|&i| degree[pools[i].t0] > 1 && degree[pools[i].t1] > 1);
        if keep.len() == before {
            return;
        }
    }
}

/// Reduces the token list to what the given pools trade, plus the tokens every route needs, and
/// adds the tokens that are on no list.
async fn scope_tokens(rpc: &RpcClient, tokens: &mut Vec<Token>, h: &HookScope<'_>) -> Result<()> {
    let erc20 = |c: Address| if c.is_zero() { WETH } else { c };
    let mut used: HashSet<Address> = h.keys.iter().flat_map(|k| [erc20(k.currency0), erc20(k.currency1)]).collect();
    tokens.retain(|t| {
        let always = if h.quick { ["WETH", "USDC", "USDT"].contains(&t.symbol.as_str()) } else { LOAN_TOKENS.contains(&t.symbol.as_str()) };
        used.remove(&t.addr) || (t.core && always)
    });
    let unlisted: Vec<Address> = used.into_iter().collect();
    let calls = unlisted.iter().map(|a| (*a, IERC20Meta::symbolCall {}.abi_encode())).collect();
    for (addr, r) in unlisted.iter().zip(multicall(rpc, calls, "latest", 200).await?) {
        let name = r.and_then(|b| IERC20Meta::symbolCall::abi_decode_returns(&b).ok()).unwrap_or_default();
        tokens.push(Token { symbol: crate::hook_bot::unlisted_symbol(&name, *addr), addr: *addr, core: false, alt_only: false });
    }
    Ok(())
}

/// Tries every hook once, by itself and with limited gas. Anyone can deploy a hook; one that
/// burns all gas would take the other quotes of its multicall down with it.
async fn vet_hooks(rpc: &RpcClient, v: &Venues, pools: &[Pool], keep: &[usize]) -> HashSet<usize> {
    const GAS: u64 = 3_000_000;
    stream::iter(keep.iter().copied())
        .map(|i| async move {
            let p = &pools[i];
            if p.alt() != Some(&Alt::V4Hook) {
                return Some(i);
            }
            // One direction may be closed. The sizes only have to buy something: 0.001 of an
            // 18-decimal token, or one 6-decimal dollar.
            for zfo in [true, false] {
                for amount in [1_000_000_000_000_000u64, 1_000_000] {
                    let (to, data) = v4_quote(v, p, zfo, U256::from(amount))?;
                    match rpc.eth_call_raw_at(None, to, &data, "latest", Some(GAS)).await {
                        Ok(r) if word(&r, 0).is_some_and(|o| !o.is_zero()) => return Some(i),
                        _ => {}
                    }
                }
            }
            None
        })
        .buffer_unordered(6)
        .filter_map(|r| async move { r })
        .collect()
        .await
}

/// Uniswap V4 has no way to list the pools of a pair, so candidates come from two sources: common
/// fee and tick-spacing combinations, and the pools DexScreener shows for each main token.
async fn discover_v4(
    rpc: &RpcClient,
    v: &Venues,
    tokens: &[Token],
    index: &HashMap<Address, usize>,
    pairs: &[(usize, usize, bool)],
    pegged: &[Vec<usize>],
    hooks: Option<HookScope<'_>>,
) -> Result<Vec<Pool>> {
    let code = rpc.call("eth_getCode", serde_json::json!([v.v4_manager, "latest"])).await?;
    if code.as_str().is_none_or(|c| c.len() < 10) {
        return Ok(Vec::new());
    }
    let mut keys: Vec<PoolKey> = Vec::new();
    let mut add = |c0: Address, c1: Address, fee: u32, spacing: i32| {
        keys.push(PoolKey { currency0: c0, currency1: c1, fee: U24::from(fee), tickSpacing: i24(spacing), hooks: Address::ZERO });
    };
    let extra: Vec<u32> = [10, 20, 30, 40, 50, 60, 70, 80, 90, 150, 200, 250, 300, 400, 600, 700, 750, 800, 900, 1000, 1500, 2000, 2500, 4000, 5000, 20_000, 30_000, 50_000].into();
    for &(i, j, both) in pairs {
        let (a, b) = (tokens[i].addr, tokens[j].addr);
        // Most V4 pools hold ETH itself, which sorts before every token.
        let other = if a == WETH { Some(b) } else if b == WETH { Some(a) } else { None };
        let (c0, c1) = other.map_or((a, b), |t| (Address::ZERO, t));
        for (fee, s) in V4_STANDARD {
            add(c0, c1, fee, s);
            if other.is_some() && both {
                add(a, b, fee, s);
            }
        }
        if both {
            for &fee in &extra {
                add(c0, c1, fee, ui_spacing(fee));
            }
        }
        if pegged.iter().any(|g| g.contains(&i) && g.contains(&j)) {
            for fee in 1..100 {
                add(c0, c1, fee, 1);
            }
        }
    }
    keys.extend(hooks.iter().flat_map(|h| h.keys.iter().cloned()));
    if !hooks.is_some_and(|h| h.quick) {
        keys.extend(dexscreener_v4(rpc, v, tokens).await);
    }
    let mut seen = HashSet::new();
    let keys: Vec<(B256, PoolKey)> = keys.into_iter().map(|k| (v4_id(&k), k)).filter(|(id, _)| seen.insert(*id)).collect();
    let calls = keys.iter().map(|(id, _)| (v.v4_view, IStateView::getSlot0Call { id: *id }.abi_encode())).collect();
    let found = multicall(rpc, calls, "latest", 500).await?;
    let mut out = Vec::new();
    for ((id, key), r) in keys.into_iter().zip(found) {
        if r.and_then(|b| word(&b, 0)).is_none_or(|p| p.is_zero()) {
            continue;
        }
        let at = |c: Address| index.get(if c.is_zero() { &WETH } else { &c }).copied();
        let (Some(t0), Some(t1)) = (at(key.currency0), at(key.currency1)) else { continue };
        if t0 == t1 || tokens[t0].alt_only || tokens[t1].alt_only {
            continue;
        }
        let hook = key.hooks.into_array();
        let flags = u16::from_be_bytes([hook[18], hook[19]]);
        let priced_by_hook = flags & HOOK_TOUCHES_SWAP != 0;
        let (fee, spacing) = (key.fee.to::<u32>(), key.tickSpacing.as_i32());
        let name = if fee == DYNAMIC_FEE { "dyn".to_string() } else { fee.to_string() };
        out.push(Pool {
            kind: if priced_by_hook { Kind::Alt(Alt::V4Hook) } else { Kind::V4 },
            label: if priced_by_hook { format!("v4hook-{name}") } else { format!("v4-{name}") },
            addr: Address::from_slice(&id[..20]),
            id,
            key: Some(key),
            fee,
            spacing,
            t0,
            t1,
        });
    }
    Ok(out)
}

/// Ids of the V4 pools DexScreener lists for our main tokens, turned into pool keys by the
/// position manager. The chain confirms every key, so a wrong answer cannot get in.
async fn dexscreener_v4(rpc: &RpcClient, v: &Venues, tokens: &[Token]) -> Vec<PoolKey> {
    if v.dexscreener == "off" {
        return Vec::new();
    }
    let Ok(http) = reqwest::Client::builder().timeout(Duration::from_secs(8)).user_agent("curl/8.5.0").build() else {
        return Vec::new();
    };
    let wanted: Vec<Address> = tokens.iter().filter(|t| t.core).map(|t| t.addr).chain([Address::ZERO]).collect();
    let total = wanted.len();
    let pages: Vec<Option<Value>> = stream::iter(wanted)
        .map(|t| {
            let (http, url) = (http.clone(), format!("{}/token-pairs/v1/ethereum/{t:#x}", v.dexscreener));
            async move { http.get(url).send().await.ok()?.error_for_status().ok()?.json::<Value>().await.ok() }
        })
        .buffer_unordered(6)
        .collect()
        .await;
    let answered = pages.iter().flatten().count();
    let mut ids: HashSet<B256> = HashSet::new();
    for p in pages.iter().flatten().filter_map(Value::as_array).flatten() {
        if p["dexId"] == "uniswap" {
            if let Some(id) = p["pairAddress"].as_str().filter(|s| s.len() == 66).and_then(|s| B256::from_str(s).ok()) {
                ids.insert(id);
            }
        }
    }
    if answered * 2 < total {
        eprintln!("[warn] DexScreener 只回应了 {answered}/{total} 次，可能会少几个 V4 池子");
    }
    let ids: Vec<B256> = ids.into_iter().collect();
    let calls = ids.iter()
        .map(|id| (v.v4_positions, IV4Positions::poolKeysCall { id: FixedBytes::<25>::from_slice(&id[..25]) }.abi_encode()))
        .collect();
    let Ok(res) = multicall(rpc, calls, "latest", 200).await else { return Vec::new() };
    ids.iter().zip(res).filter_map(|(id, r)| {
        let k = IV4Positions::poolKeysCall::abi_decode_returns(&r?).ok()?;
        let key = PoolKey { currency0: k._0, currency1: k._1, fee: k._2, tickSpacing: k._3, hooks: k._4 };
        (v4_id(&key) == *id).then_some(key)
    }).collect()
}

/// Curve pools on top of old lending markets that still answer quotes but refuse every swap
/// (seen on mainnet on 2026-12-22): pools that keep their coins in Iron Bank and in Aave.
const CURVE_DEAD: [Address; 2] =
    [address!("2dded6Da1BF5DBdF597C45fcFaa3194e53EcfeAF"), address!("DeBF20617708857ebe4F679508E7b7863a8A8EeE")];

async fn discover_curve(rpc: &RpcClient, v: &Venues, tokens: &[Token], core: &[usize]) -> Result<Vec<Pool>> {
    let mut calls = Vec::new();
    let mut asked = Vec::new();
    for (n, &i) in core.iter().enumerate() {
        for &j in &core[n + 1..] {
            // Pools holding ETH itself are registered under a placeholder address.
            for native in [false, true] {
                if native && i != 0 {
                    continue;
                }
                let from = if native { ETH_MARK } else { tokens[i].addr };
                calls.push((v.curve_registry, ICurveRegistry::find_pools_for_coinsCall { from, to: tokens[j].addr }.abi_encode()));
                asked.push((i, j, native));
            }
        }
    }
    let res = multicall(rpc, calls, "latest", 60).await?;
    let mut found = Vec::new();
    let mut calls = Vec::new();
    for ((i, j, native), r) in asked.into_iter().zip(res) {
        let list = r.and_then(|b| ICurveRegistry::find_pools_for_coinsCall::abi_decode_returns(&b).ok()).unwrap_or_default();
        for pool in list.into_iter().filter(|p| !CURVE_DEAD.contains(p)) {
            let from = if native { ETH_MARK } else { tokens[i].addr };
            calls.push((v.curve_registry, ICurveRegistry::get_coin_indicesCall { pool, from, to: tokens[j].addr }.abi_encode()));
            found.push((i, j, native, pool));
        }
    }
    let res = multicall(rpc, calls, "latest", 60).await?;
    // The two pool families differ only in the integer type of the coin index: try both.
    let mut calls = Vec::new();
    let mut ready = Vec::new();
    for ((t0, t1, native, pool), r) in found.into_iter().zip(res) {
        let Some(x) = r.and_then(|b| ICurveRegistry::get_coin_indicesCall::abi_decode_returns(&b).ok()) else { continue };
        let (Ok(i), Ok(j)) = (u8::try_from(x._0), u8::try_from(x._1)) else { continue };
        let dx = U256::from(1_000_000u64);
        calls.push((pool, ICurveStable::get_dyCall { i: i.into(), j: j.into(), dx }.abi_encode()));
        ready.push((t0, t1, native, pool, i, j, x._2));
    }
    let stable = multicall(rpc, calls, "latest", 80).await?;
    let mut seen = HashSet::new();
    Ok(ready.into_iter().zip(stable).filter_map(|((t0, t1, native, pool, i, j, under), ok)| {
        let style = if under { CurveStyle::Underlying } else if ok.is_some() { CurveStyle::Stable } else { CurveStyle::Crypto };
        seen.insert((pool, t0, t1)).then(|| Pool {
            kind: Kind::Alt(Alt::Curve { pool, i, j, style, eth: [native, false] }),
            label: "curve".into(), addr: pool, id: B256::ZERO, key: None, fee: 0, spacing: 0, t0, t1,
        })
    }).collect())
}

fn special(kind: Alt, label: &str, addr: Address, t0: usize, t1: usize) -> Pool {
    Pool { kind: Kind::Alt(kind), label: label.into(), addr, id: B256::ZERO, key: None, fee: 0, spacing: 0, t0, t1 }
}

async fn discover_fluid(rpc: &RpcClient, v: &Venues, index: &HashMap<Address, usize>) -> Result<Vec<Pool>> {
    let b = match rpc.eth_call_raw(None, v.fluid_resolver, &IFluidResolver::getAllPoolsReservesAdjustedCall {}.abi_encode()).await {
        Ok(b) if b.len() >= 64 => b,
        _ => return Ok(Vec::new()),
    };
    // An array of equally sized records that start with (pool, token0, token1).
    let n = word(&b, 1).map_or(0, |n| n.as_limbs()[0] as usize);
    if n == 0 {
        return Ok(Vec::new());
    }
    if (b.len() / 32 - 2) % n != 0 {
        return Err(anyhow!("unexpected answer from the Fluid resolver ({} bytes, {n} pools)", b.len()));
    }
    let size = (b.len() / 32 - 2) / n;
    Ok((0..n).filter_map(|k| {
        let at = |f| word(&b, 2 + k * size + f).map(as_address);
        let (dex, a, c) = (at(0)?, at(1)?, at(2)?);
        let eth = [a == ETH_MARK, c == ETH_MARK];
        let find = |t: Address, e: bool| index.get(if e { &WETH } else { &t }).copied();
        Some(special(Alt::Fluid { dex, eth }, "fluid", dex, find(a, eth[0])?, find(c, eth[1])?))
    }).collect())
}

async fn discover_metric(rpc: &RpcClient, v: &Venues, index: &HashMap<Address, usize>) -> Result<Vec<Pool>> {
    let n = match rpc.eth_call_raw(None, v.metric_factory, &IMetricFactory::nextPoolIdxCall {}.abi_encode()).await {
        Ok(b) => word(&b, 0).map_or(0, |n| n.min(U256::from(2000u64)).as_limbs()[0]),
        Err(_) => return Ok(Vec::new()),
    };
    let calls = (0..=n).map(|i| (v.metric_factory, IMetricFactory::idxToPoolCall { idx: U256::from(i) }.abi_encode())).collect();
    let pools: Vec<Address> = multicall(rpc, calls, "latest", 200).await?.into_iter()
        .filter_map(|r| Some(as_address(word(&r?, 0)?))).filter(|a| !a.is_zero()).collect();
    let calls = pools.iter().map(|p| (*p, IMetricPool::getImmutablesCall {}.abi_encode())).collect();
    let info = multicall(rpc, calls, "latest", 100).await?;
    Ok(pools.into_iter().zip(info).filter_map(|(pool, r)| {
        let r = r?;
        let t0 = *index.get(&as_address(word(&r, 1)?))?;
        let t1 = *index.get(&as_address(word(&r, 2)?))?;
        Some(special(Alt::Metric { pool }, "metric", pool, t0, t1))
    }).collect())
}

/// Conversions that are not markets at all: a fixed or slowly accruing rate, no price impact.
async fn discover_special(rpc: &RpcClient, v: &Venues, tokens: &[Token], sym: &impl Fn(&str) -> Option<usize>) -> Result<Vec<Pool>> {
    let mut out = Vec::new();
    let pocket = |b: Result<Bytes>| b.ok().and_then(|b| word(&b, 0)).map(as_address).filter(|a| !a.is_zero());
    let pocket = pocket(rpc.eth_call_raw(None, v.lite_psm, &IPsm::pocketCall {}.abi_encode()).await);
    if let (Some(pocket), Some(usdc)) = (pocket, sym("USDC")) {
        let buffer = sym("DAI").map_or(CORE[2].1, |t| tokens[t].addr);
        if let Some(dai) = sym("DAI") {
            out.push(special(Alt::Psm { psm: v.lite_psm, pocket, dai: buffer }, "psm", v.lite_psm, usdc, dai));
        }
        if let Some(usds) = sym("USDS") {
            out.push(special(Alt::Psm { psm: v.usds_psm, pocket, dai: buffer }, "psm", v.usds_psm, usdc, usds));
        }
    }
    let mut add = |a: &str, b: &str, label: &str, addr: Option<Address>, kind: &dyn Fn(Address) -> Alt| {
        if let (Some(t0), Some(t1)) = (sym(a), sym(b)) {
            let addr = addr.unwrap_or(tokens[t1].addr);
            out.push(special(kind(addr), label, addr, t0, t1));
        }
    };
    add("DAI", "USDS", "dai/usds", Some(v.dai_usds), &|_| Alt::DaiUsds);
    add("stETH", "wstETH", "wrap", None, &|token| Alt::WstEth { token });
    add("USDS", "sUSDS", "vault", None, &|vault| Alt::Vault { vault, redeemable: true });
    add("DAI", "sDAI", "vault", None, &|vault| Alt::Vault { vault, redeemable: true });
    add("crvUSD", "scrvUSD", "vault", None, &|vault| Alt::Vault { vault, redeemable: true });
    // Redeeming sUSDe goes through a cooldown, so only staking is instant.
    add("USDe", "sUSDe", "vault", None, &|vault| Alt::Vault { vault, redeemable: false });
    if let Some(steth) = sym("stETH") {
        let base = tokens[steth].addr;
        add("stETH", "WETH", "arm", Some(v.lido_arm), &|_| Alt::Arm { base });
    }
    if let Some(reth) = sym("rETH") {
        let token = tokens[reth].addr;
        add("rETH", "WETH", "burn", Some(token), &|_| Alt::RocketBurn { token });
    }
    // A venue that does not exist on this chain must not be probed forever.
    let mut live = Vec::new();
    for p in out {
        let target = match p.alt() {
            Some(Alt::DaiUsds) => v.dai_usds,
            _ => p.addr,
        };
        let code = rpc.call("eth_getCode", serde_json::json!([target, "latest"])).await?;
        if code.as_str().is_some_and(|c| c.len() > 10) {
            live.push(p);
        }
    }
    Ok(live)
}

/// Bancor routes everything through BNT, a corner few searchers watch.
async fn discover_bancor(
    rpc: &RpcClient,
    v: &Venues,
    tokens: &[Token],
    core: &[usize],
    sym: &impl Fn(&str) -> Option<usize>,
) -> Result<Vec<Pool>> {
    let Some(bnt) = sym("BNT") else { return Ok(Vec::new()) };
    let one = U256::from(10u64).pow(U256::from(18u64));
    let mut asked = Vec::new();
    let mut calls = Vec::new();
    for &t in core.iter().filter(|&&t| t != bnt) {
        let eth = t == 0;
        let a = if eth { ETH_MARK } else { tokens[t].addr };
        calls.push((v.bancor_v3_info, IBancorV3Info::tradeOutputBySourceAmountCall { source: tokens[bnt].addr, target: a, amount: one }.abi_encode()));
        calls.push((v.bancor_v2, IBancorV2::conversionPathCall { source: a, target: tokens[bnt].addr }.abi_encode()));
        asked.push((t, eth));
    }
    let res = multicall(rpc, calls, "latest", 40).await?;
    let mut out = Vec::new();
    for ((t, eth), r) in asked.into_iter().zip(res.chunks(2)) {
        if r[0].as_ref().and_then(|b| word(b, 0)).is_some_and(|x| !x.is_zero()) {
            out.push(special(Alt::BancorV3 { eth: [eth, false] }, "bancor3", v.bancor_v3, t, bnt));
        }
        let path = r[1].as_ref().and_then(|b| IBancorV2::conversionPathCall::abi_decode_returns(b).ok()).unwrap_or_default();
        if path.len() == 3 {
            out.push(special(Alt::BancorV2 { path, eth: [eth, false] }, "bancor2", v.bancor_v2, t, bnt));
        }
    }
    Ok(out)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn ladder_follows_a_curved_price_and_stops_at_its_last_size() {
        // out = 2x / (1 + x/1000)
        let real = |x: f64| 2.0 * x / (1.0 + x / 1000.0);
        let l = Ladder { nodes: [2.0, 10.0, 50.0, 200.0].map(|x| (x, real(x) / x)).to_vec(), probe: U256::ZERO };
        for x in [0.5, 5.0, 30.0, 120.0] {
            assert!((l.out(x) / real(x) - 1.0).abs() < 0.005, "{x}: {} vs {}", l.out(x), real(x));
        }
        assert_eq!(l.out(1000.0), l.out(200.0));
        let (a, c) = l.curve().unwrap();
        assert!((a - 2.0).abs() < 0.005 && (c - 0.001).abs() < 1e-4, "{a} {c}");
        assert!(Ladder::default().curve().is_none());
    }

    #[test]
    fn psm_quotes_respect_fees_room_and_a_closed_direction() {
        let v = Venues::load().unwrap();
        let psm = Alt::Psm { psm: v.lite_psm, pocket: Address::ZERO, dai: CORE[2].1 };
        let pool = special(psm.clone(), "psm", v.lite_psm, 0, 1);
        let wad = U256::from(10u64).pow(U256::from(18u64));
        let usdc = |n: u64| U256::from(n) * U256::from(1_000_000u64);
        let ask = |zfo, x, p: &[Option<U256>]| match psm.quote(&v, &pool, [CORE[0].1, CORE[2].1], zfo, x, p) {
            Quote::Known(o) => Some(o),
            _ => None,
        };
        let open = [Some(U256::ZERO), Some(U256::ZERO), Some(usdc(500)), Some(U256::from(1000u64) * wad)];
        assert_eq!(ask(true, usdc(100), &open), Some(U256::from(100u64) * wad));
        assert_eq!(ask(false, U256::from(100u64) * wad, &open), Some(usdc(100)));
        assert_eq!(ask(false, U256::from(600u64) * wad, &open), None, "only 500 USDC in the pocket");
        let halted = [Some(U256::MAX), Some(U256::ZERO), open[2], open[3]];
        assert_eq!(ask(true, usdc(100), &halted), None);
        assert_eq!(ask(true, usdc(100), &[]), None);
    }

    #[test]
    fn signed_words_and_v4_ids() {
        assert_eq!(as_tick(U256::MAX), -1);
        assert_eq!(as_tick(U256::from(887_272u64)), 887_272);
        assert_eq!(signed128(U256::MAX), -1.0);
        assert_eq!((ui_spacing(5), ui_spacing(100), ui_spacing(2500), ui_spacing(3000)), (1, 2, 50, 60));
        // ETH/USDC 0.05% on mainnet.
        let key = PoolKey { currency0: Address::ZERO, currency1: CORE[0].1, fee: U24::from(500), tickSpacing: i24(10), hooks: Address::ZERO };
        assert_eq!(v4_id(&key), B256::from_str("0x21c67e77068de97969ba93d4aab21826d33ca12bb9f565d8496e8fda8a82ca27").unwrap());
    }
}
