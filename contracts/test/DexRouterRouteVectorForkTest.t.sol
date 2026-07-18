// SPDX-License-Identifier: MIT
pragma solidity ^0.8.26;

import "forge-std/Test.sol";
import {IDexRouter} from "../src/interfaces/IDexRouter.sol";

interface IERC20Minimal {
    function transfer(address to, uint256 amount) external returns (bool);
}

contract DexRouterRouteVectorForkTest is Test {
    address internal constant DEFAULT_MAINNET_DEX_ROUTER = 0x926839622688B6d21DE3cEe05F0bBBD200B894bB;
    uint256 internal constant MAX_STEPS = 64;

    IDexRouter public router;

    function _routesJsonPath() internal view returns (string memory) {
        try vm.envString("ROUTES_JSON_PATH") returns (string memory overridePath) {
            return overridePath;
        } catch {
            return string.concat(vm.projectRoot(), "/../test-data/verification_routes.json");
        }
    }

    function _routerAddress() internal view returns (address) {
        try vm.envAddress("DEX_ROUTER_ADDRESS") returns (address overrideAddress) {
            return overrideAddress;
        } catch {
            return DEFAULT_MAINNET_DEX_ROUTER;
        }
    }

    function _forkLatest() internal view returns (bool) {
        try vm.envBool("FORK_LATEST") returns (bool value) {
            return value;
        } catch {
            return false;
        }
    }

    function _routeStart() internal view returns (uint256) {
        try vm.envUint("ROUTE_START") returns (uint256 value) {
            return value;
        } catch {
            return 0;
        }
    }

    function _routeLimit() internal view returns (uint256) {
        try vm.envUint("ROUTE_LIMIT") returns (uint256 value) {
            return value;
        } catch {
            return type(uint256).max;
        }
    }

    function setUp() public {
        string memory path = _routesJsonPath();
        string memory json = vm.readFile(path);

        uint256 snapshotBlock = 0;
        try vm.parseJsonUint(json, ".snapshotBlock") returns (uint256 blockNumber) {
            snapshotBlock = blockNumber;
        } catch {}

        try vm.envString("MAINNET_RPC_URL") returns (string memory url) {
            if (!_forkLatest() && snapshotBlock > 0) {
                vm.createSelectFork(url, snapshotBlock);
            } else {
                vm.createSelectFork(url);
            }
        } catch {
            if (!_forkLatest() && snapshotBlock > 0) {
                vm.createSelectFork(vm.rpcUrl("mainnet"), snapshotBlock);
            } else {
                vm.createSelectFork(vm.rpcUrl("mainnet"));
            }
        }

        router = IDexRouter(_routerAddress());
        require(address(router).code.length > 0, "DexRouter code missing");
    }

    function test_MainnetFork_RouteVectorsExecute() public {
        string memory path = _routesJsonPath();
        string memory json = vm.readFile(path);
        uint256 len = vm.parseJsonUint(json, ".count");
        uint256 start = _routeStart();
        uint256 limit = _routeLimit();
        uint256 end = start + limit;
        if (end > len || end < start) {
            end = len;
        }

        for (uint256 i = start; i < end; i++) {
            uint256 snapshotId = vm.snapshot();
            _runRouteVector(json, i);
            vm.revertTo(snapshotId);
        }
    }

    function _runRouteVector(string memory json, uint256 idx) internal {
        string memory baseKey = string.concat(".routes[", vm.toString(idx), "]");
        string memory name = vm.parseJsonString(json, string.concat(baseKey, ".name"));
        address tokenIn = vm.parseJsonAddress(json, string.concat(baseKey, ".tokenIn"));
        uint256 amountIn = vm.parseJsonUint(json, string.concat(baseKey, ".amountIn"));
        uint256 expectedAmountOut = vm.parseJsonUint(json, string.concat(baseKey, ".expectedAmountOut"));

        IDexRouter.SwapRoute memory route = _parseRoute(json, string.concat(baseKey, ".route"));
        route.recipient = address(this);
        route.deadline = block.timestamp + 1000;
        route.minAmountOut = 0;

        deal(tokenIn, address(this), amountIn);
        _safeTransfer(tokenIn, address(router), amountIn);

        uint256 startGas = gasleft();
        uint256 amountOut = router.swap{gas: 20_000_000}(route);
        uint256 gasUsed = startGas - gasleft();

        emit log_named_string("route", name);
        emit log_named_uint("amountOut", amountOut);
        emit log_named_uint("expectedAmountOut", expectedAmountOut);
        emit log_named_uint("gasUsed", gasUsed);
        assertGt(amountOut, 0, "route output must be positive");
    }

    function _parseRoute(string memory json, string memory routeKey) internal pure returns (IDexRouter.SwapRoute memory) {
        uint256 minAmountOut = vm.parseJsonUint(json, string.concat(routeKey, ".minAmountOut"));
        address recipient = vm.parseJsonAddress(json, string.concat(routeKey, ".recipient"));
        uint256 deadline = vm.parseJsonUint(json, string.concat(routeKey, ".deadline"));

        IDexRouter.SwapStep[] memory temp = new IDexRouter.SwapStep[](MAX_STEPS);
        uint256 stepCount = 0;
        for (uint256 i = 0; i < MAX_STEPS; i++) {
            string memory stepKey = string.concat(routeKey, ".steps[", vm.toString(i), "]");
            try vm.parseJsonUint(json, string.concat(stepKey, ".protocolId")) returns (uint256 protocolId) {
                temp[i] = IDexRouter.SwapStep({
                    protocolId: uint8(protocolId),
                    pool: vm.parseJsonAddress(json, string.concat(stepKey, ".pool")),
                    tokenIn: vm.parseJsonAddress(json, string.concat(stepKey, ".tokenIn")),
                    tokenOut: vm.parseJsonAddress(json, string.concat(stepKey, ".tokenOut")),
                    amountIn: vm.parseJsonUint(json, string.concat(stepKey, ".amountIn")),
                    extraData: vm.parseJsonBytes(json, string.concat(stepKey, ".extraData"))
                });
                stepCount++;
            } catch {
                break;
            }
        }

        IDexRouter.SwapStep[] memory steps = new IDexRouter.SwapStep[](stepCount);
        for (uint256 i = 0; i < stepCount; i++) {
            steps[i] = temp[i];
        }

        return IDexRouter.SwapRoute({
            steps: steps,
            minAmountOut: minAmountOut,
            recipient: recipient,
            deadline: deadline
        });
    }

    function _safeTransfer(address token, address to, uint256 amount) internal {
        (bool success, bytes memory returndata) =
            token.call(abi.encodeCall(IERC20Minimal.transfer, (to, amount)));
        require(success, "token transfer reverted");
        if (returndata.length > 0) {
            require(abi.decode(returndata, (bool)), "token transfer failed");
        }
    }
}
