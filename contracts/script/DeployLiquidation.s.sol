// SPDX-License-Identifier: MIT
pragma solidity 0.8.28;

import {LiquidationExecutor} from "../src/LiquidationExecutor.sol";

interface ScriptVm {
    function startBroadcast() external;
    function stopBroadcast() external;
}

/// @notice 使用方式（在本地终端自行传入 keystore/Ledger，切勿将私钥写入代码或聊天）：
///   forge script script/DeployLiquidation.s.sol --rpc-url <RPC_URL> --account <KEYSTORE_NAME> --broadcast
contract DeployLiquidation {
    ScriptVm constant vm = ScriptVm(address(uint160(uint256(keccak256("hevm cheat code")))));

    // Ethereum Mainnet canonical addresses
    address constant MORPHO_BLUE = 0xBBBBBbbBBb9cC5e90e3b3Af64bdAF62C37EEFFCb;
    address constant AAVE_V3_POOL = 0x87870Bca3F3fD6335C3F4ce8392D69350B4fA4E2;
    address constant WETH = 0xC02aaA39b223FE8D0A0e5C4F27eAD9083C756Cc2;
    address constant KYBER_ROUTER_V2 = 0x6131B5fae19EA4f9D964eAc0408E4408b66337b5;

    function run() external returns (LiquidationExecutor deployed) {
        vm.startBroadcast();
        deployed = new LiquidationExecutor(MORPHO_BLUE, AAVE_V3_POOL, WETH);
        deployed.setRouterApproved(KYBER_ROUTER_V2, true);
        vm.stopBroadcast();
    }
}
