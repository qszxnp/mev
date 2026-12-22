// SPDX-License-Identifier: MIT
pragma solidity 0.8.28;

import {AtomicArbExecutor} from "../src/AtomicArbExecutor.sol";

contract MockERC20 {
    string public name;
    mapping(address => uint256) public balanceOf;
    mapping(address => mapping(address => uint256)) public allowance;

    constructor(string memory _name) {
        name = _name;
    }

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

contract MockWETH is MockERC20 {
    constructor() MockERC20("WETH") {}

    receive() external payable {
        balanceOf[msg.sender] += msg.value;
    }

    function withdraw(uint256 wad) external {
        require(balanceOf[msg.sender] >= wad, "weth_bal");
        balanceOf[msg.sender] -= wad;
        (bool ok,) = msg.sender.call{value: wad}("");
        require(ok, "eth_send");
    }
}

contract MockMorpho {
    function flashLoan(address token, uint256 assets, bytes calldata data) external {
        require(MockERC20(token).transfer(msg.sender, assets), "loan_out");
        AtomicArbExecutor(payable(msg.sender)).onMorphoFlashLoan(assets, data);
        require(MockERC20(token).transferFrom(msg.sender, address(this), assets), "loan_repay");
    }
}

contract MockDexProfit {
    MockWETH public weth;

    constructor(MockWETH _weth) {
        weth = _weth;
    }

    function fakeProfitableSwap(uint256 extraProfit) external {
        weth.mint(msg.sender, extraProfit);
    }
}

interface Vm {
    function prank(address) external;
    function roll(uint256) external;
    function coinbase(address) external;
    function deal(address, uint256) external;
    function expectRevert(bytes4) external;
    function expectRevert(bytes calldata) external;
}

contract AtomicArbExecutorTest {
    Vm constant vm = Vm(address(uint160(uint256(keccak256("hevm cheat code")))));

    MockWETH weth;
    MockMorpho morpho;
    MockDexProfit dex;
    AtomicArbExecutor exec;

    address executorBot = address(0xB07);
    address attacker = address(0xBAD);
    address builder = address(0xC01B);

    function setUp() public {
        weth = new MockWETH();
        morpho = new MockMorpho();
        dex = new MockDexProfit(weth);
        exec = new AtomicArbExecutor(address(morpho), address(weth));

        // 模拟 Morpho 池子流动性 & WETH 底层 ETH
        weth.mint(address(morpho), 100 ether);
        vm.deal(address(weth), 100 ether);

        exec.setExecutor(executorBot, true);
        vm.coinbase(builder);
    }

    function testFlashLoanArbWithCoinbaseBribe() public {
        AtomicArbExecutor.CallStep[] memory steps = new AtomicArbExecutor.CallStep[](1);
        steps[0] = AtomicArbExecutor.CallStep({
            target: address(dex),
            value: 0,
            data: abi.encodeWithSelector(MockDexProfit.fakeProfitableSwap.selector, 0.05 ether)
        });

        AtomicArbExecutor.ArbPlan memory plan = AtomicArbExecutor.ArbPlan({
            profitToken: address(weth),
            minProfit: 0.04 ether,
            bribeWei: 0.02 ether,
            deadline: block.number + 1,
            unwrapWethForBribe: true,
            steps: steps
        });

        uint256 builderBefore = builder.balance;
        vm.prank(executorBot);
        uint256 profit = exec.executeMorphoFlashArb(address(weth), 10 ether, plan);

        require(profit == 0.05 ether, "wrong profit");
        require(builder.balance == builderBefore + 0.02 ether, "builder not bribed");
        require(weth.balanceOf(address(exec)) == 0.03 ether, "wrong net weth");
    }

    function testUnauthorizedExecutorReverts() public {
        AtomicArbExecutor.CallStep[] memory steps = new AtomicArbExecutor.CallStep[](1);
        steps[0] = AtomicArbExecutor.CallStep({
            target: address(dex),
            value: 0,
            data: abi.encodeWithSelector(MockDexProfit.fakeProfitableSwap.selector, 0.05 ether)
        });

        AtomicArbExecutor.ArbPlan memory plan = AtomicArbExecutor.ArbPlan({
            profitToken: address(weth),
            minProfit: 0.01 ether,
            bribeWei: 0,
            deadline: block.number,
            unwrapWethForBribe: false,
            steps: steps
        });

        vm.prank(attacker);
        vm.expectRevert(AtomicArbExecutor.NotExecutor.selector);
        exec.executeMorphoFlashArb(address(weth), 1 ether, plan);
    }

    function testDirectCallbackSpoofReverts() public {
        vm.prank(attacker);
        vm.expectRevert(AtomicArbExecutor.InvalidCallbackCaller.selector);
        exec.onMorphoFlashLoan(1 ether, "");
    }

    function testPausedReverts() public {
        exec.setPaused(true);

        AtomicArbExecutor.CallStep[] memory steps = new AtomicArbExecutor.CallStep[](1);
        steps[0] = AtomicArbExecutor.CallStep({
            target: address(dex),
            value: 0,
            data: abi.encodeWithSelector(MockDexProfit.fakeProfitableSwap.selector, 0.05 ether)
        });

        AtomicArbExecutor.ArbPlan memory plan = AtomicArbExecutor.ArbPlan({
            profitToken: address(weth),
            minProfit: 0.01 ether,
            bribeWei: 0,
            deadline: block.number,
            unwrapWethForBribe: false,
            steps: steps
        });

        vm.prank(executorBot);
        vm.expectRevert(AtomicArbExecutor.Paused.selector);
        exec.executeDirectArb(plan);
    }

    function testDeadlinePassedReverts() public {
        vm.roll(100);
        AtomicArbExecutor.CallStep[] memory steps = new AtomicArbExecutor.CallStep[](1);
        steps[0] = AtomicArbExecutor.CallStep({
            target: address(dex),
            value: 0,
            data: abi.encodeWithSelector(MockDexProfit.fakeProfitableSwap.selector, 0.05 ether)
        });

        AtomicArbExecutor.ArbPlan memory plan = AtomicArbExecutor.ArbPlan({
            profitToken: address(weth),
            minProfit: 0.01 ether,
            bribeWei: 0,
            deadline: 99,
            unwrapWethForBribe: false,
            steps: steps
        });

        vm.prank(executorBot);
        vm.expectRevert(
            abi.encodeWithSelector(AtomicArbExecutor.DeadlinePassed.selector, 100, 99)
        );
        exec.executeDirectArb(plan);
    }

    function testBribeExceedsProfitReverts() public {
        AtomicArbExecutor.CallStep[] memory steps = new AtomicArbExecutor.CallStep[](1);
        steps[0] = AtomicArbExecutor.CallStep({
            target: address(dex),
            value: 0,
            data: abi.encodeWithSelector(MockDexProfit.fakeProfitableSwap.selector, 0.05 ether)
        });

        AtomicArbExecutor.ArbPlan memory plan = AtomicArbExecutor.ArbPlan({
            profitToken: address(weth),
            minProfit: 0.01 ether,
            bribeWei: 0.06 ether,
            deadline: block.number + 1,
            unwrapWethForBribe: true,
            steps: steps
        });

        vm.prank(executorBot);
        vm.expectRevert(AtomicArbExecutor.BribeExceedsProfit.selector);
        exec.executeMorphoFlashArb(address(weth), 10 ether, plan);
    }

    function testFlashLoanTokenMismatchReverts() public {
        AtomicArbExecutor.CallStep[] memory steps = new AtomicArbExecutor.CallStep[](1);
        steps[0] = AtomicArbExecutor.CallStep({
            target: address(dex),
            value: 0,
            data: abi.encodeWithSelector(MockDexProfit.fakeProfitableSwap.selector, 0.05 ether)
        });

        AtomicArbExecutor.ArbPlan memory plan = AtomicArbExecutor.ArbPlan({
            profitToken: address(weth),
            minProfit: 0.01 ether,
            bribeWei: 0,
            deadline: block.number + 1,
            unwrapWethForBribe: false,
            steps: steps
        });

        vm.prank(executorBot);
        vm.expectRevert(AtomicArbExecutor.TokenMismatch.selector);
        exec.executeMorphoFlashArb(address(0xDEAD), 10 ether, plan);
    }
}
