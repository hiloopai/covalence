"""Verify canonical Prolly queries with a CID-pinned, fuel-metered WebAssembly export."""

import base64
import hashlib
import struct

import wasmtime

MODULE_CID = "bafkreidvywu454ozybkoz5aecxf5p22r2j2jko2ddqkmobzb62gobdntwe"
MAX_INPUT = 4 << 20
MAX_BLOCKS = 4096
MAX_REQUEST = 4096
MAX_OUTPUT = 1 << 20
MAX_MEMORY = 64 << 20
MAX_GAS = 1_000_000_000
DEFAULT_GAS = 100_000_000
_CID_BYTES = 36


class ReplayError(Exception):
    """The verifier could not certify this request."""


class ModuleMismatch(ReplayError):
    """The module does not hash to the configured export CID."""


class InvalidRequest(ReplayError):
    """The request does not have the canonical form this export accepts."""


class InvalidRoot(ReplayError):
    """The root or a reachable node violates the Prolly validity contract."""


class RootNotAdmitted(ReplayError):
    """This verifier has no completed validity check for the request's root."""


class Corrupt(ReplayError):
    """A supplied block has an invalid name or fails its hash check."""


class IncompleteProof(ReplayError):
    """The guest read a block missing from its proof store."""


class GasExhausted(ReplayError):
    """The WebAssembly runtime interrupted execution at the fuel limit."""


class BudgetExceeded(ReplayError):
    """An input, output or configured resource limit was exceeded."""


_GUEST_ERRORS = {
    1: InvalidRequest,
    2: InvalidRoot,
    3: Corrupt,
    4: IncompleteProof,
    5: BudgetExceeded,
}


def _frame(args: bytes, proof: dict[bytes, bytes]) -> bytearray:
    if len(args) > MAX_REQUEST or len(proof) > MAX_BLOCKS:
        raise BudgetExceeded("request bytes or proof block count")
    frame = bytearray(struct.pack("<I", len(args)))
    frame.extend(args)
    for cid, block in proof.items():
        if len(cid) != _CID_BYTES:
            raise Corrupt("proof CID length")
        if len(frame) + _CID_BYTES + 4 + len(block) > MAX_INPUT:
            raise BudgetExceeded("framed input bytes")
        frame.extend(cid)
        frame.extend(struct.pack("<I", len(block)))
        frame.extend(block)
    return frame


class Verifier:
    """Keep a compiled export and the CIDs this verifier has fully validated."""

    def __init__(self, wasm: bytes):
        """Hash the module before compiling it and require an import-free guest."""
        raw_sha256 = bytes.fromhex("01551220") + hashlib.sha256(wasm).digest()
        cid = "b" + base64.b32encode(raw_sha256).decode("ascii").rstrip("=").lower()
        if cid != MODULE_CID:
            raise ModuleMismatch(cid)
        config = wasmtime.Config()
        config.consume_fuel = True
        self._engine = wasmtime.Engine(config)
        self._module = wasmtime.Module(self._engine, wasm)
        if self._module.imports:
            raise ModuleMismatch("reference module has imports")
        self._valid_roots = set()

    def _replay(self, export, args, proof, gas):
        if type(gas) is not int or not 0 <= gas <= MAX_GAS:
            raise BudgetExceeded("fuel allowance")
        frame = _frame(args, proof)
        with wasmtime.Store(self._engine) as store:
            store.set_limits(memory_size=MAX_MEMORY, instances=1, memories=1)
            store.set_fuel(gas)
            stage = "instantiate"
            try:
                guest = wasmtime.Instance(store, self._module, []).exports(store)
                stage = "input"
                ptr = guest["input"](store, len(frame))
                if not ptr:
                    raise BudgetExceeded("guest input")
                memory = guest["memory"]
                memory.write(store, frame, ptr)
                stage = export
                code = guest[export](store)
                if code:
                    raise _GUEST_ERRORS.get(code, ReplayError)(export)
                stage = "output"
                n = guest["output_len"](store)
                start = guest["output"](store)
                if not _CID_BYTES <= n <= _CID_BYTES + MAX_OUTPUT:
                    raise ReplayError("invalid guest result length")
                return bytes(memory.read(store, start, start + n))
            except wasmtime.Trap as error:
                if error.trap_code == wasmtime.TrapCode.OUT_OF_FUEL:
                    raise GasExhausted(stage) from error
                raise ReplayError(f"guest trap during {stage}") from error

    def admit(self, root: bytes, blocks: dict[bytes, bytes], *, gas=DEFAULT_GAS) -> None:
        """Validate the complete closure in a fresh guest and remember the root."""
        bound_root = self._replay("valid", root, blocks, gas)
        if bound_root != root:
            raise InvalidRoot("validity result names another root")
        self._valid_roots.add(bound_root)

    def verify(self, request: bytes, proof: dict[bytes, bytes], *, gas=DEFAULT_GAS) -> bytes:
        """Return the guest's encoded rows after replay under an admitted root."""
        result = self._replay("query", request, proof, gas)
        if result[:_CID_BYTES] not in self._valid_roots:
            raise RootNotAdmitted(result[:_CID_BYTES].hex())
        return result[_CID_BYTES:]
