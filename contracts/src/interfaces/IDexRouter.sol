// SPDX-License-Identifier: MIT
pragma solidity ^0.8.20;

/// @title IDexRouter
/// @notice Minimal interface for executing Rust-generated DEX route vectors.
interface IDexRouter {
    struct SwapStep {
        uint8 protocolId;
        address pool;
        address tokenIn;
        address tokenOut;
        uint256 amountIn;
        bytes extraData;
    }

    struct SwapRoute {
        SwapStep[] steps;
        uint256 minAmountOut;
        address recipient;
        uint256 deadline;
    }

    function swap(SwapRoute calldata route) external payable returns (uint256 amountOut);
    function WETH() external view returns (address);
}
