// SPDX-License-Identifier: MIT
pragma solidity 0.8.28;

import {LiquidationExecutor, MarketParams} from "../src/LiquidationExecutor.sol";

contract LMockERC20 {
    mapping(address => uint256) public balanceOf;
    mapping(address => mapping(address => uint256)) public allowance;

    function mint(address to, uint256 amount) external {
        balanceOf[to] += amount;
    }

    function approve(address spender, uint256 amount) external returns (bool) {
        allowance[msg.sender][spender] = amount;
        return true;
    }

    function transfer(address to, uint256 amount) external returns (bool) {
        require(balanceOf[msg.sender] >= amount, "bal");
        balanceOf[msg.sender] -= amount;
        balanceOf[to] += amount;
        return true;
    }

    function transferFrom(address from, address to, uint256 amount) external returns (bool) {
        require(balanceOf[from] >= amount, "bal");
        require(allowance[from][msg.sender] >= amount, "allow");
        allowance[from][msg.sender] -= amount;
        balanceOf[from] -= amount;
        balanceOf[to] += amount;
        return true;
    }
}

contract LMockWETH is LMockERC20 {
    receive() external payable {
        balanceOf[msg.sender] += msg.value;
    }

    function withdraw(uint256 wad) external {
        require(balanceOf[msg.sender] >= wad, "weth");
        balanceOf[msg.sender] -= wad;
        (bool ok,) = msg.sender.call{value: wad}("");
        require(ok, "eth");
    }
}

contract LMockRouter {
    function swap(address tokenIn, address tokenOut, uint256 amountIn, uint256 amountOut) external {
        require(LMockERC20(tokenIn).transferFrom(msg.sender, address(this), amountIn), "pull");
        LMockERC20(tokenOut).mint(msg.sender, amountOut);
    }
}

contract LMockMorpho {
    function flashLoan(address token, uint256 assets, bytes calldata data) external {
        require(LMockERC20(token).transfer(msg.sender, assets), "out");
        LiquidationExecutor(payable(msg.sender)).onMorphoFlashLoan(assets, data);
        require(LMockERC20(token).transferFrom(msg.sender, address(this), assets), "repay");
    }

    function liquidate(
        MarketParams memory params,
        address,
        uint256,
        uint256,
        bytes calldata data
    ) external returns (uint256, uint256) {
        uint256 seizedCol = 1.05 ether;
        uint256 repaidLoan = 1000e6;
        LMockERC20(params.collateralToken).mint(msg.sender, seizedCol);
        LiquidationExecutor(payable(msg.sender)).onMorphoLiquidate(repaidLoan, data);
        require(
            LMockERC20(params.loanToken).transferFrom(msg.sender, address(this), repaidLoan),
            "liq_repay"
        );
        return (seizedCol, repaidLoan);
    }
}

contract LMockAavePool {
    function liquidationCall(
        address collateralAsset,
        address debtAsset,
        address,
        uint256 debtToCover,
        bool
    ) external {
        require(LMockERC20(debtAsset).transferFrom(msg.sender, address(this), debtToCover), "debt");
        // Simulate 5% liquidation bonus
        LMockERC20(collateralAsset).mint(msg.sender, 1.05 ether);
    }
}

interface LVm {
    function prank(address) external;
    function coinbase(address) external;
    function deal(address, uint256) external;
    function expectRevert(bytes4) external;
    function expectRevert(bytes calldata) external;
}

contract LiquidationExecutorTest {
    LVm constant vm = LVm(address(uint160(uint256(keccak256("hevm cheat code")))));

    LMockERC20 usdc;
    LMockWETH weth;
    LMockRouter router;
    LMockMorpho morpho;
    LMockAavePool aave;
    LiquidationExecutor exec;

    address bot = address(0xB07);
    address attacker = address(0xBAD);
    address builder = address(0xC01B);

    function setUp() public {
        usdc = new LMockERC20();
        weth = new LMockWETH();
        router = new LMockRouter();
        morpho = new LMockMorpho();
        aave = new LMockAavePool();
        exec = new LiquidationExecutor(address(morpho), address(aave), address(weth));

        usdc.mint(address(morpho), 100_000e6);
        vm.deal(address(weth), 100 ether);

        exec.setExecutor(bot, true);
        exec.setRouterApproved(address(router), true);
        vm.coinbase(builder);
    }

    function testMorphoLiquidationProfitAndZeroAllowance() public {
        MarketParams memory mp = MarketParams({
            loanToken: address(usdc),
            collateralToken: address(weth),
            oracle: address(1),
            irm: address(2),
            lltv: 0.86e18
        });

        bytes memory swapData = abi.encodeWithSelector(
            LMockRouter.swap.selector, address(weth), address(usdc), 1.05 ether, 1050e6
        );

        LiquidationExecutor.MorphoLiqPlan memory plan = LiquidationExecutor.MorphoLiqPlan({
            params: mp,
            borrower: address(0x1234),
            seizedAssets: 0,
            repaidShares: 1000e6,
            swapRouter: address(router),
            swapCalldata: swapData,
            minProfit: 40e6,
            bribeWei: 0,
            deadline: block.number + 1,
            unwrapWethForBribe: false
        });

        vm.prank(bot);
        uint256 profit = exec.liquidateMorpho(plan);

        require(profit == 50e6, "morpho profit");
        require(usdc.balanceOf(address(exec)) == 50e6, "usdc bal");
        require(weth.allowance(address(exec), address(router)) == 0, "router allowance not reset");
        require(usdc.allowance(address(exec), address(morpho)) == 0, "morpho allowance not reset");
    }

    function testAaveFlashLiquidationViaMorpho() public {
        bytes memory swapData = abi.encodeWithSelector(
            LMockRouter.swap.selector, address(weth), address(usdc), 1.05 ether, 1060e6
        );

        LiquidationExecutor.AaveLiqPlan memory plan = LiquidationExecutor.AaveLiqPlan({
            collateralAsset: address(weth),
            debtAsset: address(usdc),
            borrower: address(0x5678),
            debtToCover: 1000e6,
            swapRouter: address(router),
            swapCalldata: swapData,
            minProfit: 50e6,
            bribeWei: 0,
            deadline: block.number + 1,
            unwrapWethForBribe: false
        });

        vm.prank(bot);
        uint256 profit = exec.liquidateAave(plan);

        require(profit == 60e6, "aave profit");
        require(usdc.balanceOf(address(exec)) == 60e6, "usdc bal");
        require(usdc.allowance(address(exec), address(aave)) == 0, "aave allowance not reset");
        require(usdc.allowance(address(exec), address(morpho)) == 0, "morpho allowance not reset");
    }

    function testUnapprovedRouterReverts() public {
        MarketParams memory mp = MarketParams({
            loanToken: address(usdc),
            collateralToken: address(weth),
            oracle: address(1),
            irm: address(2),
            lltv: 0.86e18
        });

        LiquidationExecutor.MorphoLiqPlan memory plan = LiquidationExecutor.MorphoLiqPlan({
            params: mp,
            borrower: address(0x1234),
            seizedAssets: 0,
            repaidShares: 1000e6,
            swapRouter: attacker,
            swapCalldata: "",
            minProfit: 1e6,
            bribeWei: 0,
            deadline: block.number,
            unwrapWethForBribe: false
        });

        vm.prank(bot);
        vm.expectRevert(
            abi.encodeWithSelector(LiquidationExecutor.RouterNotApproved.selector, attacker)
        );
        exec.liquidateMorpho(plan);
    }

    function testUnprofitableLiquidationReverts() public {
        MarketParams memory mp = MarketParams({
            loanToken: address(usdc),
            collateralToken: address(weth),
            oracle: address(1),
            irm: address(2),
            lltv: 0.86e18
        });

        bytes memory swapData = abi.encodeWithSelector(
            LMockRouter.swap.selector, address(weth), address(usdc), 1.05 ether, 1005e6
        );

        LiquidationExecutor.MorphoLiqPlan memory plan = LiquidationExecutor.MorphoLiqPlan({
            params: mp,
            borrower: address(0x1234),
            seizedAssets: 0,
            repaidShares: 1000e6,
            swapRouter: address(router),
            swapCalldata: swapData,
            minProfit: 20e6,
            bribeWei: 0,
            deadline: block.number,
            unwrapWethForBribe: false
        });

        vm.prank(bot);
        vm.expectRevert(
            abi.encodeWithSelector(LiquidationExecutor.InsufficientProfit.selector, 5e6, 20e6)
        );
        exec.liquidateMorpho(plan);
    }

    function testSpoofedMorphoCallbacksRevert() public {
        vm.prank(attacker);
        vm.expectRevert(LiquidationExecutor.InvalidCallbackCaller.selector);
        exec.onMorphoLiquidate(100, "");

        vm.prank(attacker);
        vm.expectRevert(LiquidationExecutor.InvalidCallbackCaller.selector);
        exec.onMorphoFlashLoan(100, "");
    }
}
