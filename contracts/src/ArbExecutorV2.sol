// SPDX-License-Identifier: MIT
pragma solidity 0.8.28;

interface IERC20V2 {
    function balanceOf(address account) external view returns (uint256);
    function approve(address spender, uint256 amount) external returns (bool);
}

interface IWETHV2 {
    function withdraw(uint256 wad) external;
}

interface IMorphoV2 {
    function flashLoan(address token, uint256 assets, bytes calldata data) external;
}

/// @title ArbExecutorV2
/// @notice Minimal atomic arbitrage executor with a built-in read-only probe.
///  - `probe`: executes arbitrary call steps inside a Morpho Blue flash loan and
///    always reverts with `ProbeResult(balanceOf(measureToken))`. Used via eth_call
///    to measure exact on-chain execution output without spending funds.
///  - `execute`: owner-only; runs the same steps atomically, repays the 0-fee
///    Morpho flash loan, enforces minProfit/deadline and can pay a coinbase bribe.
contract ArbExecutorV2 {
    error NotOwner();
    error Paused();
    error ZeroAddress();
    error InvalidCaller();
    error DeadlinePassed(uint256 currentBlock, uint256 deadline);
    error StepFailed(uint256 index, bytes reason);
    error InsufficientProfit(uint256 actualProfit, uint256 minProfit);
    error BribeExceedsProfit();
    error BribeTransferFailed();
    error TransferFailed();
    error ProbeResult(uint256 balance);

    event Executed(address indexed loanToken, uint256 loanAmount, uint256 profit, uint256 bribeWei);

    struct CallStep {
        address target;
        uint256 value;
        bytes data;
    }

    address public immutable morpho;
    address public immutable weth;
    address public owner;
    bool public paused;

    modifier onlyOwner() {
        if (msg.sender != owner) revert NotOwner();
        _;
    }

    constructor(address _morpho, address _weth) {
        if (_morpho == address(0) || _weth == address(0)) revert ZeroAddress();
        morpho = _morpho;
        weth = _weth;
        owner = msg.sender;
    }

    receive() external payable {}

    function setPaused(bool p) external onlyOwner { paused = p; }

    function withdrawERC20(address token, address to, uint256 amount) external onlyOwner {
        (bool ok, bytes memory ret) = token.call(abi.encodeWithSelector(0xa9059cbb, to, amount));
        if (!ok || (ret.length != 0 && !abi.decode(ret, (bool)))) revert TransferFailed();
    }

    function withdrawETH(address payable to, uint256 amount) external onlyOwner {
        (bool ok,) = to.call{value: amount}("");
        if (!ok) revert TransferFailed();
    }

    /// @notice Execute steps inside a Morpho flash loan and revert with the
    /// resulting `measureToken` balance. Intended only for `eth_call` simulation.
    function probe(
        address loanToken,
        uint256 loanAmount,
        CallStep[] calldata steps,
        address measureToken
    ) external {
        IMorphoV2(morpho).flashLoan(
            loanToken,
            loanAmount,
            abi.encode(loanToken, steps, measureToken, true)
        );
    }

    /// @notice Execute an atomic flash-loan arbitrage. Only the owner can call.
    function execute(
        address loanToken,
        uint256 loanAmount,
        CallStep[] calldata steps,
        uint256 minProfit,
        uint256 deadline,
        uint256 bribeWei
    ) external onlyOwner returns (uint256 profit) {
        if (paused) revert Paused();
        if (deadline != 0 && block.number > deadline) revert DeadlinePassed(block.number, deadline);
        uint256 startBal = IERC20V2(loanToken).balanceOf(address(this));
        IMorphoV2(morpho).flashLoan(
            loanToken,
            loanAmount,
            abi.encode(loanToken, steps, loanToken, false)
        );
        uint256 endBal = IERC20V2(loanToken).balanceOf(address(this));
        if (endBal <= startBal) revert InsufficientProfit(0, minProfit);
        unchecked { profit = endBal - startBal; }
        if (profit < minProfit) revert InsufficientProfit(profit, minProfit);
        if (bribeWei > 0) {
            if (bribeWei > profit) revert BribeExceedsProfit();
            IWETHV2(weth).withdraw(bribeWei);
            (bool ok,) = block.coinbase.call{value: bribeWei}("");
            if (!ok) revert BribeTransferFailed();
        }
        emit Executed(loanToken, loanAmount, profit, bribeWei);
    }

    function onMorphoFlashLoan(uint256 assets, bytes calldata data) external {
        if (msg.sender != morpho) revert InvalidCaller();
        (address loanToken, CallStep[] memory steps, address measureToken, bool isProbe) =
            abi.decode(data, (address, CallStep[], address, bool));
        uint256 len = steps.length;
        for (uint256 i = 0; i < len; ++i) {
            (bool ok, bytes memory ret) = steps[i].target.call{value: steps[i].value}(steps[i].data);
            if (!ok) revert StepFailed(i, ret);
        }
        if (isProbe) {
            revert ProbeResult(IERC20V2(measureToken).balanceOf(address(this)));
        }
        // approve Morpho to pull back the 0-fee flash loan principal
        (bool ok, bytes memory ret) =
            loanToken.call(abi.encodeWithSelector(0x095ea7b3, morpho, assets));
        if (!ok || (ret.length != 0 && !abi.decode(ret, (bool)))) revert TransferFailed();
    }
}
