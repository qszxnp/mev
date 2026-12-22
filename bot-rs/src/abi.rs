use alloy_primitives::{address, b256, Address, FixedBytes};
use alloy_sol_types::sol;

// Canonical Ethereum Mainnet contract addresses
pub const AAVE_V3_POOL: Address = address!("87870Bca3F3fD6335C3F4ce8392D69350B4fA4E2");
pub const MORPHO_BLUE: Address = address!("BBBBBbbBBb9cC5e90e3b3Af64bdAF62C37EEFFCb");
pub const WETH: Address = address!("C02aaA39b223FE8D0A0e5C4F27eAD9083C756Cc2");
pub const KYBER_ROUTER_V2: Address = address!("6131B5fae19EA4f9D964eAc0408E4408b66337b5");
pub const MULTICALL3: Address = address!("cA11bde05977b3631167028862bE2a173976CA11");
pub const AAVE_DATA_PROVIDER: Address = address!("0a16f2FCC0D44FaE41cc54e079281D84A363bECD");
pub const AAVE_ORACLE: Address = address!("54586bE62E3c3580375aE3723C145253060Ca0C2");

// Verified event topic0 hashes
pub const TOPIC_AAVE_BORROW: FixedBytes<32> =
    b256!("b3d084820fb1a9decffb176436bd02558d15fac9b0ddfed8c465bc7359d7dce0");
pub const TOPIC_AAVE_LIQ: FixedBytes<32> =
    b256!("e413a321e8681d831f4dbccbca790d2952b56f977908e45be37335533e005286");
pub const TOPIC_MORPHO_BORROW: FixedBytes<32> =
    b256!("570954540bed6b1304a87dfe815a5eda4a648f7097a16240dcd85c9b5fd42a43");
pub const TOPIC_MORPHO_LIQ: FixedBytes<32> =
    b256!("a4946ede45d0c6f06a0f5ce92c9ad3b4751452d2fe0e25010783bcab57a67e41");

sol! {
    #[derive(Debug, PartialEq, Eq)]
    struct MarketParams {
        address loanToken;
        address collateralToken;
        address oracle;
        address irm;
        uint256 lltv;
    }

    #[derive(Debug, PartialEq, Eq)]
    struct MorphoLiqPlan {
        MarketParams params;
        address borrower;
        uint256 seizedAssets;
        uint256 repaidShares;
        address swapRouter;
        bytes swapCalldata;
        uint256 minProfit;
        uint256 bribeWei;
        uint256 deadline;
        bool unwrapWethForBribe;
    }

    #[derive(Debug, PartialEq, Eq)]
    struct AaveLiqPlan {
        address collateralAsset;
        address debtAsset;
        address borrower;
        uint256 debtToCover;
        address swapRouter;
        bytes swapCalldata;
        uint256 minProfit;
        uint256 bribeWei;
        uint256 deadline;
        bool unwrapWethForBribe;
    }

    #[derive(Debug, PartialEq, Eq)]
    struct CallStep {
        address target;
        uint256 value;
        bytes data;
    }

    #[derive(Debug, PartialEq, Eq)]
    struct ArbPlan {
        address profitToken;
        uint256 minProfit;
        uint256 bribeWei;
        uint256 deadline;
        bool unwrapWethForBribe;
        CallStep[] steps;
    }

    interface IAtomicArbExecutor {
        function owner() external view returns (address);
        function paused() external view returns (bool);
        function weth() external view returns (address);
        function morpho() external view returns (address);
        function executors(address account) external view returns (bool);
        function executeDirectArb(ArbPlan calldata plan) external returns (uint256 profit);
        function executeMorphoFlashArb(address loanToken, uint256 loanAmount, ArbPlan calldata plan) external returns (uint256 profit);
    }

    interface ILiquidationExecutor {
        function owner() external view returns (address);
        function paused() external view returns (bool);
        function weth() external view returns (address);
        function morpho() external view returns (address);
        function aavePool() external view returns (address);
        function executors(address account) external view returns (bool);
        function approvedRouters(address router) external view returns (bool);
        function liquidateMorpho(MorphoLiqPlan calldata plan) external returns (uint256 profit);
        function liquidateAave(AaveLiqPlan calldata plan) external returns (uint256 profit);
        function withdrawERC20(address token, address to, uint256 amount) external;
        function withdrawETH(address to, uint256 amount) external;
    }

    interface IWETH9 {
        function withdraw(uint256 wad) external;
    }

    struct Call3 {
        address target;
        bool allowFailure;
        bytes callData;
    }

    struct Result3 {
        bool success;
        bytes returnData;
    }

    interface IMulticall3 {
        function aggregate3(Call3[] calldata calls) external payable returns (Result3[] memory returnData);
        function getCurrentBlockTimestamp() external view returns (uint256 timestamp);
    }

    struct AaveTokenData {
        string symbol;
        address tokenAddress;
    }

    interface IAaveProtocolDataProvider {
        function getAllReservesTokens() external view returns (AaveTokenData[] memory);
        function getUserReserveData(address asset, address user) external view returns (
            uint256 currentATokenBalance,
            uint256 currentStableDebt,
            uint256 currentVariableDebt,
            uint256 principalStableDebt,
            uint256 scaledVariableDebt,
            uint256 stableBorrowRate,
            uint256 liquidityRate,
            uint40 stableRateLastUpdated,
            bool usageAsCollateralEnabled
        );
        function getReserveConfigurationData(address asset) external view returns (
            uint256 decimals,
            uint256 ltv,
            uint256 liquidationThreshold,
            uint256 liquidationBonus,
            uint256 reserveFactor,
            bool usageAsCollateralEnabled,
            bool borrowingEnabled,
            bool stableBorrowRateEnabled,
            bool isActive,
            bool isFrozen
        );
    }

    interface IAaveOracle {
        function getAssetPrice(address asset) external view returns (uint256);
    }

    interface IUniswapV2Factory {
        function getPair(address a, address b) external view returns (address);
    }

    interface IUniswapV3Factory {
        function getPool(address a, address b, uint24 fee) external view returns (address);
    }

    interface IUniswapV3Pool {
        function liquidity() external view returns (uint128);
    }

    struct PopulatedTick {
        int24 tick;
        int128 liquidityNet;
        uint128 liquidityGross;
    }

    interface ITickLens {
        function getPopulatedTicksInWord(address pool, int16 tickBitmapIndex) external view returns (PopulatedTick[] memory populatedTicks);
    }

    struct QuoteParams {
        address tokenIn;
        address tokenOut;
        uint256 amountIn;
        uint24 fee;
        uint160 sqrtPriceLimitX96;
    }

    interface IQuoterV2 {
        function quoteExactInputSingle(QuoteParams memory params) external returns (
            uint256 amountOut, uint160 sqrtPriceX96After, uint32 initializedTicksCrossed, uint256 gasEstimate
        );
    }

    struct ExactInputSingleParams {
        address tokenIn;
        address tokenOut;
        uint24 fee;
        address recipient;
        uint256 amountIn;
        uint256 amountOutMinimum;
        uint160 sqrtPriceLimitX96;
    }

    /// SwapRouter02: amountIn == 0 means "spend the router's own balance of tokenIn".
    interface ISwapRouter02 {
        function exactInputSingle(ExactInputSingleParams calldata params) external payable returns (uint256 amountOut);
    }

    interface IUniswapV2Pair {
        function token0() external view returns (address);
        function getReserves() external view returns (uint112 reserve0, uint112 reserve1, uint32 blockTimestampLast);
        function swap(uint256 amount0Out, uint256 amount1Out, address to, bytes calldata data) external;
    }

    struct EModeCategory {
        uint16 ltv;
        uint16 liquidationThreshold;
        uint16 liquidationBonus;
        address priceSource;
        string label;
    }

    interface IAaveV3Pool {
        function getConfiguration(address asset) external view returns (uint256);
        function getEModeCategoryCollateralBitmap(uint8 id) external view returns (uint128);
        function getUserEMode(address user) external view returns (uint256);
        function getEModeCategoryData(uint8 id) external view returns (EModeCategory memory);
        function getUserAccountData(address user) external view returns (
            uint256 totalCollateralBase,
            uint256 totalDebtBase,
            uint256 availableBorrowsBase,
            uint256 currentLiquidationThreshold,
            uint256 ltv,
            uint256 healthFactor
        );
    }

    interface IMorphoBlue {
        function idToMarketParams(bytes32 id) external view returns (
            address loanToken,
            address collateralToken,
            address oracle,
            address irm,
            uint256 lltv
        );
        function market(bytes32 id) external view returns (
            uint128 totalSupplyAssets,
            uint128 totalSupplyShares,
            uint128 totalBorrowAssets,
            uint128 totalBorrowShares,
            uint128 lastUpdate,
            uint128 fee
        );
        function position(bytes32 id, address user) external view returns (
            uint256 supplyShares,
            uint128 borrowShares,
            uint128 collateral
        );
    }

    #[derive(Debug)]
    struct MorphoMarket {
        uint128 totalSupplyAssets;
        uint128 totalSupplyShares;
        uint128 totalBorrowAssets;
        uint128 totalBorrowShares;
        uint128 lastUpdate;
        uint128 fee;
    }

    interface IIrm {
        function borrowRateView(MarketParams memory marketParams, MorphoMarket memory market) external view returns (uint256);
    }

    interface IOracle {
        function price() external view returns (uint256);
    }

    interface IERC20Meta {
        function symbol() external view returns (string);
        function decimals() external view returns (uint8);
        function balanceOf(address account) external view returns (uint256);
        function transfer(address to, uint256 amount) external returns (bool);
        function approve(address spender, uint256 amount) external returns (bool);
    }
}

/// Decode ERC-20 `symbol()` return bytes, handling both standard ABI `string`
/// and legacy non-standard `bytes32` symbols (e.g. MKR).
pub fn decode_erc20_symbol(bytes: &[u8]) -> Option<String> {
    if bytes.is_empty() {
        return None;
    }
    if bytes.len() == 32 {
        let end = bytes.iter().position(|&b| b == 0).unwrap_or(bytes.len());
        let s = String::from_utf8_lossy(&bytes[..end]).trim().to_string();
        return if s.is_empty() { None } else { Some(s) };
    }
    if bytes.len() >= 64 {
        let offset = u64::from_be_bytes(bytes[24..32].try_into().ok()?) as usize;
        if offset + 32 <= bytes.len() {
            let len = u64::from_be_bytes(bytes[offset + 24..offset + 32].try_into().ok()?) as usize;
            let start = offset + 32;
            if start + len <= bytes.len() {
                let s = String::from_utf8_lossy(&bytes[start..start + len])
                    .trim()
                    .to_string();
                if !s.is_empty() {
                    return Some(s);
                }
            }
        }
    }
    None
}
