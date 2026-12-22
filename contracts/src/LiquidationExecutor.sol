// SPDX-License-Identifier: MIT
pragma solidity 0.8.28;

interface IERC20Liq {
    function balanceOf(address account) external view returns (uint256);
}

interface IWETHLiq {
    function withdraw(uint256 wad) external;
}

struct MarketParams {
    address loanToken;
    address collateralToken;
    address oracle;
    address irm;
    uint256 lltv;
}

interface IMorphoLiq {
    function flashLoan(address token, uint256 assets, bytes calldata data) external;
    function liquidate(
        MarketParams memory marketParams,
        address borrower,
        uint256 seizedAssets,
        uint256 repaidShares,
        bytes calldata data
    ) external returns (uint256, uint256);
}

interface IAaveV3PoolLiq {
    function liquidationCall(
        address collateralAsset,
        address debtAsset,
        address user,
        uint256 debtToCover,
        bool receiveAToken
    ) external;
}

/// @title LiquidationExecutor
/// @notice 透明、无后门、零本金原子清算执行器（Solidity 0.8.28 + Cancun EIP-1153）
/// @dev 支持两条核心路径：
///      1. Morpho Blue 原生回调清算（onMorphoLiquidate）：先拿抵押品、回调内兑换成借贷币、归还欠款
///      2. Aave V3 清算（借助 Morpho Blue 0% 手续费闪电贷）：借债务币 → liquidationCall → 兑换抵押品 → 归还闪电贷
///      安全保护：
///      - owner + executors 多钱包白名单 + paused 熔断开关
///      - approvedRouters 兑换路由白名单（防止 executor 被滥用调用任意目标）
///      - EIP-1153 瞬态存储状态锁（防重入、防伪造回调、执行期 SSTORE = 0）
///      - deadline 区块号校验 + minProfit 最低利润断言 + 授权用完归零
contract LiquidationExecutor {
    // -------------------------------------------------------------------------
    // Errors
    // -------------------------------------------------------------------------
    error NotOwner();
    error NotExecutor();
    error Paused();
    error RouterNotApproved(address router);
    error DeadlinePassed(uint256 currentBlock, uint256 deadline);
    error ZeroAddress();
    error InvalidCallbackCaller();
    error InvalidLockState();
    error SwapFailed(bytes reason);
    error InsufficientProfit(uint256 actualProfit, uint256 minProfit);
    error BribeTransferFailed();
    error BribeExceedsProfit();
    error TokenMismatch();
    error TransferFailed();
    error InvalidMode();

    // -------------------------------------------------------------------------
    // Events
    // -------------------------------------------------------------------------
    event OwnershipTransferred(address indexed prevOwner, address indexed newOwner);
    event ExecutorUpdated(address indexed executor, bool allowed);
    event RouterUpdated(address indexed router, bool allowed);
    event PauseUpdated(bool paused);
    event MorphoLiquidated(
        address indexed borrower,
        address indexed loanToken,
        address indexed collateralToken,
        uint256 profit,
        uint256 bribeWei
    );
    event AaveLiquidated(
        address indexed borrower,
        address indexed debtAsset,
        address indexed collateralAsset,
        uint256 debtCovered,
        uint256 profit,
        uint256 bribeWei
    );

    // -------------------------------------------------------------------------
    // State & Constants
    // -------------------------------------------------------------------------
    bytes32 private constant LOCK_SLOT =
        0x4c49515f4c4f434b5f534c4f545f563100000000000000000000000000000001;

    uint256 private constant LOCK_IDLE = 0;
    uint256 private constant LOCK_MORPHO_LIQ = 1;
    uint256 private constant LOCK_AAVE_FLASH = 2;
    uint256 private constant LOCK_IN_CALLBACK = 3;

    address public immutable morpho;
    address public immutable aavePool;
    address public immutable weth;

    address public owner;
    bool public paused;
    mapping(address => bool) public executors;
    mapping(address => bool) public approvedRouters;

    // -------------------------------------------------------------------------
    // Structs
    // -------------------------------------------------------------------------
    struct MorphoLiqPlan {
        MarketParams params;
        address borrower;
        uint256 seizedAssets; // 与 repaidShares 二选一填 > 0
        uint256 repaidShares;
        address swapRouter;
        bytes swapCalldata;
        uint256 minProfit;
        uint256 bribeWei;
        uint256 deadline;
        bool unwrapWethForBribe;
    }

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

    // Internal callback payloads
    struct MorphoCbData {
        address loanToken;
        address collateralToken;
        uint256 colBalBefore;
        address swapRouter;
        bytes swapCalldata;
    }

    struct AaveCbData {
        address collateralAsset;
        address debtAsset;
        address borrower;
        uint256 debtToCover;
        uint256 colBalBefore;
        address swapRouter;
        bytes swapCalldata;
    }

    // -------------------------------------------------------------------------
    // Modifiers
    // -------------------------------------------------------------------------
    modifier onlyOwner() {
        if (msg.sender != owner) revert NotOwner();
        _;
    }

    modifier onlyExecutor() {
        if (!executors[msg.sender] && msg.sender != owner) revert NotExecutor();
        _;
    }

    modifier whenNotPaused() {
        if (paused) revert Paused();
        _;
    }

    // -------------------------------------------------------------------------
    // Constructor & Admin
    // -------------------------------------------------------------------------
    constructor(address _morpho, address _aavePool, address _weth) {
        if (_morpho == address(0) || _aavePool == address(0) || _weth == address(0)) {
            revert ZeroAddress();
        }
        owner = msg.sender;
        morpho = _morpho;
        aavePool = _aavePool;
        weth = _weth;
        executors[msg.sender] = true;
        emit OwnershipTransferred(address(0), msg.sender);
        emit ExecutorUpdated(msg.sender, true);
    }

    receive() external payable {}

    function transferOwnership(address newOwner) external onlyOwner {
        if (newOwner == address(0)) revert ZeroAddress();
        emit OwnershipTransferred(owner, newOwner);
        owner = newOwner;
    }

    function setExecutor(address executor, bool allowed) external onlyOwner {
        if (executor == address(0)) revert ZeroAddress();
        executors[executor] = allowed;
        emit ExecutorUpdated(executor, allowed);
    }

    function setRouterApproved(address router, bool allowed) external onlyOwner {
        if (router == address(0)) revert ZeroAddress();
        approvedRouters[router] = allowed;
        emit RouterUpdated(router, allowed);
    }

    function setPaused(bool _paused) external onlyOwner {
        paused = _paused;
        emit PauseUpdated(_paused);
    }

    function withdrawETH(address payable to, uint256 amount) external onlyOwner {
        if (to == address(0)) revert ZeroAddress();
        (bool ok,) = to.call{value: amount}("");
        if (!ok) revert TransferFailed();
    }

    function withdrawERC20(address token, address to, uint256 amount) external onlyOwner {
        if (to == address(0)) revert ZeroAddress();
        _safeTransfer(token, to, amount);
    }

    // -------------------------------------------------------------------------
    // Execution Entrypoints
    // -------------------------------------------------------------------------

    /// @notice 执行 Morpho Blue 零本金回调清算
    function liquidateMorpho(MorphoLiqPlan calldata plan)
        external
        onlyExecutor
        whenNotPaused
        returns (uint256 profit)
    {
        if (plan.deadline != 0 && block.number > plan.deadline) {
            revert DeadlinePassed(block.number, plan.deadline);
        }
        if (!approvedRouters[plan.swapRouter]) revert RouterNotApproved(plan.swapRouter);
        if (_getLock() != LOCK_IDLE) revert InvalidLockState();

        _setLock(LOCK_MORPHO_LIQ);

        uint256 startLoanBal = IERC20Liq(plan.params.loanToken).balanceOf(address(this));
        uint256 colBalBefore = IERC20Liq(plan.params.collateralToken).balanceOf(address(this));

        bytes memory cb = abi.encode(
            MorphoCbData({
                loanToken: plan.params.loanToken,
                collateralToken: plan.params.collateralToken,
                colBalBefore: colBalBefore,
                swapRouter: plan.swapRouter,
                swapCalldata: plan.swapCalldata
            })
        );

        IMorphoLiq(morpho).liquidate(
            plan.params, plan.borrower, plan.seizedAssets, plan.repaidShares, cb
        );

        // 清理残留授权
        _safeApprove(plan.params.loanToken, morpho, 0);

        profit = _checkProfitAndBribe(
            plan.params.loanToken,
            startLoanBal,
            plan.minProfit,
            plan.bribeWei,
            plan.unwrapWethForBribe
        );

        _setLock(LOCK_IDLE);
        emit MorphoLiquidated(
            plan.borrower,
            plan.params.loanToken,
            plan.params.collateralToken,
            profit,
            plan.bribeWei
        );
    }

    /// @notice 借助 Morpho Blue 0% 手续费闪电贷执行 Aave V3 清算
    function liquidateAave(AaveLiqPlan calldata plan)
        external
        onlyExecutor
        whenNotPaused
        returns (uint256 profit)
    {
        if (plan.deadline != 0 && block.number > plan.deadline) {
            revert DeadlinePassed(block.number, plan.deadline);
        }
        if (!approvedRouters[plan.swapRouter]) revert RouterNotApproved(plan.swapRouter);
        if (_getLock() != LOCK_IDLE) revert InvalidLockState();

        _setLock(LOCK_AAVE_FLASH);

        uint256 startDebtBal = IERC20Liq(plan.debtAsset).balanceOf(address(this));
        uint256 colBalBefore = IERC20Liq(plan.collateralAsset).balanceOf(address(this));

        bytes memory cb = abi.encode(
            AaveCbData({
                collateralAsset: plan.collateralAsset,
                debtAsset: plan.debtAsset,
                borrower: plan.borrower,
                debtToCover: plan.debtToCover,
                colBalBefore: colBalBefore,
                swapRouter: plan.swapRouter,
                swapCalldata: plan.swapCalldata
            })
        );

        IMorphoLiq(morpho).flashLoan(plan.debtAsset, plan.debtToCover, cb);

        // 清理残留授权
        _safeApprove(plan.debtAsset, morpho, 0);

        profit = _checkProfitAndBribe(
            plan.debtAsset,
            startDebtBal,
            plan.minProfit,
            plan.bribeWei,
            plan.unwrapWethForBribe
        );

        _setLock(LOCK_IDLE);
        emit AaveLiquidated(
            plan.borrower,
            plan.debtAsset,
            plan.collateralAsset,
            plan.debtToCover,
            profit,
            plan.bribeWei
        );
    }

    // -------------------------------------------------------------------------
    // Morpho Callbacks
    // -------------------------------------------------------------------------

    function onMorphoLiquidate(uint256 repaidAssets, bytes calldata data) external {
        if (msg.sender != morpho) revert InvalidCallbackCaller();
        if (_getLock() != LOCK_MORPHO_LIQ) revert InvalidLockState();
        _setLock(LOCK_IN_CALLBACK);

        MorphoCbData memory cb = abi.decode(data, (MorphoCbData));

        if (cb.collateralToken != cb.loanToken) {
            uint256 colNow = IERC20Liq(cb.collateralToken).balanceOf(address(this));
            uint256 seized = colNow > cb.colBalBefore ? colNow - cb.colBalBefore : 0;
            if (seized > 0 && cb.swapCalldata.length > 0) {
                _swapViaRouter(cb.collateralToken, cb.swapRouter, seized, cb.swapCalldata);
            }
        }

        _safeApprove(cb.loanToken, morpho, repaidAssets);
    }

    function onMorphoFlashLoan(uint256 assets, bytes calldata data) external {
        if (msg.sender != morpho) revert InvalidCallbackCaller();
        if (_getLock() != LOCK_AAVE_FLASH) revert InvalidLockState();
        _setLock(LOCK_IN_CALLBACK);

        AaveCbData memory cb = abi.decode(data, (AaveCbData));

        // 1. 授权 Aave V3 并执行清算
        _safeApprove(cb.debtAsset, aavePool, cb.debtToCover);
        IAaveV3PoolLiq(aavePool).liquidationCall(
            cb.collateralAsset, cb.debtAsset, cb.borrower, cb.debtToCover, false
        );
        _safeApprove(cb.debtAsset, aavePool, 0);

        // 2. 将没收的抵押品通过白名单路由兑换回债务代币
        if (cb.collateralAsset != cb.debtAsset) {
            uint256 colNow = IERC20Liq(cb.collateralAsset).balanceOf(address(this));
            uint256 seized = colNow > cb.colBalBefore ? colNow - cb.colBalBefore : 0;
            if (seized > 0 && cb.swapCalldata.length > 0) {
                _swapViaRouter(cb.collateralAsset, cb.swapRouter, seized, cb.swapCalldata);
            }
        }

        // 3. 授权 Morpho 精确收回本金（0% 手续费）
        _safeApprove(cb.debtAsset, morpho, assets);
    }

    // -------------------------------------------------------------------------
    // Internal Helpers
    // -------------------------------------------------------------------------
    function _swapViaRouter(
        address tokenIn,
        address router,
        uint256 amountIn,
        bytes memory swapCalldata
    ) internal {
        _safeApprove(tokenIn, router, 0);
        _safeApprove(tokenIn, router, amountIn);
        (bool ok, bytes memory ret) = router.call(swapCalldata);
        if (!ok) revert SwapFailed(ret);
        _safeApprove(tokenIn, router, 0);
    }

    function _checkProfitAndBribe(
        address profitToken,
        uint256 startBal,
        uint256 minProfit,
        uint256 bribeWei,
        bool unwrapWethForBribe
    ) internal returns (uint256 profit) {
        uint256 endBal = IERC20Liq(profitToken).balanceOf(address(this));
        if (endBal <= startBal) revert InsufficientProfit(0, minProfit);
        unchecked {
            profit = endBal - startBal;
        }
        if (profit < minProfit) revert InsufficientProfit(profit, minProfit);

        if (bribeWei > 0) {
            if (unwrapWethForBribe) {
                if (profitToken != weth) revert TokenMismatch();
                // Never let a bribe eat into pre-existing contract WETH.
                if (bribeWei > profit) revert BribeExceedsProfit();
                IWETHLiq(weth).withdraw(bribeWei);
            }
            (bool ok,) = block.coinbase.call{value: bribeWei}("");
            if (!ok) revert BribeTransferFailed();
        }
    }

    function _getLock() internal view returns (uint256 val) {
        bytes32 slot = LOCK_SLOT;
        assembly {
            val := tload(slot)
        }
    }

    function _setLock(uint256 val) internal {
        bytes32 slot = LOCK_SLOT;
        assembly {
            tstore(slot, val)
        }
    }

    function _safeTransfer(address token, address to, uint256 amount) internal {
        (bool ok, bytes memory ret) =
            token.call(abi.encodeWithSelector(0xa9059cbb, to, amount));
        if (!ok || (ret.length != 0 && !abi.decode(ret, (bool)))) revert TransferFailed();
    }

    function _safeApprove(address token, address spender, uint256 amount) internal {
        (bool ok, bytes memory ret) =
            token.call(abi.encodeWithSelector(0x095ea7b3, spender, amount));
        if (!ok || (ret.length != 0 && !abi.decode(ret, (bool)))) revert TransferFailed();
    }
}
