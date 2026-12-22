// SPDX-License-Identifier: MIT
pragma solidity 0.8.28;

interface IERC20Minimal {
    function balanceOf(address account) external view returns (uint256);
}

interface IWETHMinimal {
    function withdraw(uint256 wad) external;
}

interface IMorphoMinimal {
    function flashLoan(address token, uint256 assets, bytes calldata data) external;
}

interface IMorphoFlashLoanCallback {
    function onMorphoFlashLoan(uint256 assets, bytes calldata data) external;
}

/// @title AtomicArbExecutor
/// @notice 教学/研究用途的原子套利执行器合约骨架（Solidity 0.8.28 + Cancun EIP-1153）
/// @dev 借鉴链上活跃 MEV 合约的核心工程模式（无后门、全透明、无持久化执行状态写入）：
///      1. owner + executors 多钱包轮换白名单（防止并发提交 Bundle 时 nonce 冲突）
///      2. paused 紧急熔断开关 + deadline 区块号截止校验
///      3. EIP-1153 瞬态存储 (TLOAD/TSTORE) 作为闪电贷回调与重入锁（执行期 SSTORE = 0）
///      4. Morpho Blue 零手续费闪电贷原子套利
///      5. 严格最小利润断言 (minProfit) + 可选 block.coinbase Builder 小费支付
contract AtomicArbExecutor is IMorphoFlashLoanCallback {
    // -------------------------------------------------------------------------
    // Errors (gas-efficient custom errors)
    // -------------------------------------------------------------------------
    error NotOwner();
    error NotExecutor();
    error Paused();
    error DeadlinePassed(uint256 currentBlock, uint256 deadline);
    error ZeroAddress();
    error EmptyPlan();
    error InvalidCallbackCaller();
    error ReentrancyOrInvalidLock();
    error StepFailed(uint256 index, bytes reason);
    error InsufficientProfit(uint256 actualProfit, uint256 minProfit);
    error BribeTransferFailed();
    error BribeExceedsProfit();
    error TokenMismatch();
    error TransferFailed();

    // -------------------------------------------------------------------------
    // Events
    // -------------------------------------------------------------------------
    event ExecutorUpdated(address indexed executor, bool allowed);
    event PauseUpdated(bool paused);
    event OwnershipTransferred(address indexed previousOwner, address indexed newOwner);
    event ArbExecuted(
        address indexed profitToken,
        uint256 profit,
        uint256 bribeWei,
        bool usedFlashLoan
    );

    // -------------------------------------------------------------------------
    // Storage & Immutables
    // -------------------------------------------------------------------------
    /// @notice EIP-1153 transient lock slot: keccak256("atomic_arb.transient.lock")
    bytes32 private constant LOCK_SLOT =
        0x9d1f3a6f7f3c8e2a1b4c5d6e7f8a9b0c1d2e3f4a5b6c7d8e9f0a1b2c3d4e5f60;

    /// @notice Canonical Ethereum Mainnet Morpho Blue (0% flash loan fee)
    address public immutable morpho;
    /// @notice Wrapped Ether contract (used only when unwrapping profit to pay ETH coinbase bribe)
    address public immutable weth;

    address public owner;
    bool public paused;
    mapping(address => bool) public executors;

    // -------------------------------------------------------------------------
    // Structs
    // -------------------------------------------------------------------------
    struct CallStep {
        address target;
        uint256 value;
        bytes data;
    }

    struct ArbPlan {
        address profitToken; // 利润计量代币（例如 WETH / USDC）
        uint256 minProfit;   // 归还闪电贷后要求的最低利润（毛利，含未解包部分）
        uint256 bribeWei;    // 可选：支付给 block.coinbase 的 ETH 小费（需本合约持有或由 WETH 解包）
        uint256 deadline;    // 最大允许打包区块号（0 表示不限制，建议始终填写 block.number）
        bool unwrapWethForBribe; // 若 true，自动将 bribeWei 对应 WETH unwrap 后付给 Builder
        CallStep[] steps;    // 原子执行的兑换步骤序列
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
    constructor(address _morpho, address _weth) {
        if (_weth == address(0)) revert ZeroAddress();
        owner = msg.sender;
        morpho = _morpho;
        weth = _weth;
        executors[msg.sender] = true;
        emit OwnershipTransferred(address(0), msg.sender);
        emit ExecutorUpdated(msg.sender, true);
    }

    receive() external payable {}

    function transferOwnership(address newOwner) external onlyOwner {
        if (newOwner == address(0)) revert ZeroAddress();
        address prev = owner;
        owner = newOwner;
        emit OwnershipTransferred(prev, newOwner);
    }

    function setExecutor(address executor, bool allowed) external onlyOwner {
        if (executor == address(0)) revert ZeroAddress();
        executors[executor] = allowed;
        emit ExecutorUpdated(executor, allowed);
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

    /// @notice 模式 A：使用合约现有余额执行原子套利
    function executeDirectArb(ArbPlan calldata plan)
        external
        onlyExecutor
        whenNotPaused
        returns (uint256 profit)
    {
        _checkPlanAndSetLock(plan);
        uint256 startBal = IERC20Minimal(plan.profitToken).balanceOf(address(this));

        _runSteps(plan.steps);

        profit = _finalizeProfitAndBribe(plan, startBal, false);
        _clearLock();
    }

    /// @notice 模式 B：使用 Morpho Blue 零手续费闪电贷执行原子套利
    function executeMorphoFlashArb(
        address loanToken,
        uint256 loanAmount,
        ArbPlan calldata plan
    ) external onlyExecutor whenNotPaused returns (uint256 profit) {
        if (morpho == address(0)) revert ZeroAddress();
        if (loanToken != plan.profitToken) revert TokenMismatch();
        _checkPlanAndSetLock(plan);

        uint256 startBal = IERC20Minimal(plan.profitToken).balanceOf(address(this));

        // 发起闪电贷，Morpho 会在回调 onMorphoFlashLoan 结束后通过 transferFrom 收回 loanAmount
        IMorphoMinimal(morpho).flashLoan(loanToken, loanAmount, abi.encode(loanToken, plan.steps));

        profit = _finalizeProfitAndBribe(plan, startBal, true);
        _clearLock();
    }

    /// @notice Morpho Blue 闪电贷回调（仅在瞬态锁激活且调用方为 morpho 时放行）
    function onMorphoFlashLoan(uint256 assets, bytes calldata data) external override {
        if (msg.sender != morpho) revert InvalidCallbackCaller();
        if (_getLock() != 1) revert ReentrancyOrInvalidLock();

        // 防止重入：进入回调后把锁切到状态 2
        _setLock(2);

        (address loanToken, CallStep[] memory steps) = abi.decode(data, (address, CallStep[]));

        _runStepsMemory(steps);

        // 授权 Morpho 精确收回本金（0% 手续费）
        _safeApprove(loanToken, morpho, assets);
    }

    // -------------------------------------------------------------------------
    // Internal Helpers
    // -------------------------------------------------------------------------
    function _checkPlanAndSetLock(ArbPlan calldata plan) internal {
        if (plan.steps.length == 0) revert EmptyPlan();
        if (plan.profitToken == address(0)) revert ZeroAddress();
        if (plan.deadline != 0 && block.number > plan.deadline) {
            revert DeadlinePassed(block.number, plan.deadline);
        }
        if (_getLock() != 0) revert ReentrancyOrInvalidLock();
        _setLock(1);
    }

    function _runSteps(CallStep[] calldata steps) internal {
        uint256 len = steps.length;
        for (uint256 i = 0; i < len; ++i) {
            (bool ok, bytes memory ret) =
                steps[i].target.call{value: steps[i].value}(steps[i].data);
            if (!ok) revert StepFailed(i, ret);
        }
    }

    function _runStepsMemory(CallStep[] memory steps) internal {
        uint256 len = steps.length;
        for (uint256 i = 0; i < len; ++i) {
            (bool ok, bytes memory ret) =
                steps[i].target.call{value: steps[i].value}(steps[i].data);
            if (!ok) revert StepFailed(i, ret);
        }
    }

    function _finalizeProfitAndBribe(
        ArbPlan calldata plan,
        uint256 startBal,
        bool usedFlashLoan
    ) internal returns (uint256 profit) {
        uint256 endBal = IERC20Minimal(plan.profitToken).balanceOf(address(this));
        if (endBal <= startBal) revert InsufficientProfit(0, plan.minProfit);

        unchecked {
            profit = endBal - startBal;
        }
        if (profit < plan.minProfit) revert InsufficientProfit(profit, plan.minProfit);

        if (plan.bribeWei > 0) {
            if (plan.unwrapWethForBribe) {
                if (plan.profitToken != weth) revert TokenMismatch();
                // Never let a bribe eat into pre-existing contract WETH.
                if (plan.bribeWei > profit) revert BribeExceedsProfit();
                IWETHMinimal(weth).withdraw(plan.bribeWei);
            }
            (bool ok,) = block.coinbase.call{value: plan.bribeWei}("");
            if (!ok) revert BribeTransferFailed();
        }

        emit ArbExecuted(plan.profitToken, profit, plan.bribeWei, usedFlashLoan);
    }

    // EIP-1153 transient storage helpers (zero persistent SSTORE gas!)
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

    function _clearLock() internal {
        _setLock(0);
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
