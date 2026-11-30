"""Exercise the reference boundary against the structure_query example's fixture."""

import sys
import unittest
from pathlib import Path

from verifier import (
    MAX_BLOCKS, MAX_GAS, MAX_INPUT, MAX_REQUEST, BudgetExceeded, Corrupt,
    GasExhausted, IncompleteProof, InvalidRequest, InvalidRoot, ModuleMismatch,
    RootNotAdmitted, Verifier,
)

GUEST = Path(__file__).parent / "guest/target/wasm32-unknown-unknown/release/covalence_structure_query_export.wasm"


class ReplayTests(unittest.TestCase):
    """Check each outcome with a fresh verifier and a frozen fixture."""

    @classmethod
    def setUpClass(cls):
        cls.wasm = GUEST.read_bytes()
        cls.root = (cls.fixture / "root").read_bytes()
        cls.blocks = {
            bytes.fromhex(path.name): path.read_bytes()
            for path in (cls.fixture / "blocks").iterdir()
        }

    def setUp(self):
        self.verifier = Verifier(self.wasm)

    def case(self, name):
        path = self.fixture / "requests" / name
        keys = map(bytes.fromhex, (path / "proof").read_text().splitlines())
        return (path / "request").read_bytes(), {key: self.blocks[key] for key in keys}

    def test_completed_proof_after_admission(self):
        request, proof = self.case("range-cross-leaves")
        with self.assertRaises(RootNotAdmitted):
            self.verifier.verify(request, proof)
        self.verifier.admit(self.root, self.blocks)
        expected = (self.fixture / "requests/range-cross-leaves/expected").read_bytes()
        self.assertEqual(self.verifier.verify(request, proof), expected)
        with self.assertRaises(IncompleteProof):
            self.verifier.verify(request, {})

    def test_missing_upper_boundary_is_incomplete(self):
        request, proof = self.case("range-cross-leaves")
        # The range ends at 1493. This leaf holds both its last included key
        # (1492) and the first excluded key (1494). Pin the leaf's content ID.
        boundary = bytes.fromhex(
            "01711e2003631639134641540af29e0fd21f40d5fa0e466c0caae48e634a2634c7568e08"
        )
        self.assertIn(bytes.fromhex("8244000005d41902ea8244000005d61902eb"), proof[boundary])
        self.verifier.admit(self.root, self.blocks)
        del proof[boundary]
        with self.assertRaises(IncompleteProof):
            self.verifier.verify(request, proof)

    def test_corrupt_block_is_rejected_even_outside_path(self):
        request, proof = self.case("get-middle")
        self.verifier.admit(self.root, self.blocks)
        for key in (self.root, next(k for k in self.blocks if k not in proof)):
            damaged = proof | {key: self.blocks[key] + b"!"}
            with self.assertRaises(Corrupt):
                self.verifier.verify(request, damaged)

    def test_invalid_root_and_off_path_premise(self):
        # The first child link promises seven rows; the leaf contains six.
        # Name the modified bytes by their actual DRISL/BLAKE3 CID.
        bad_root = bytes.fromhex(
            "01711e203d0206da4f855afb83588275138f4d382276fb9ad91ab6ea2659c120a0eef9d9"
        )
        base = self.blocks[self.root]
        before = bytes.fromhex("83440000000006d82a")
        after = bytes.fromhex("83440000000007d82a")
        self.assertEqual(base.count(before), 1)
        changed = base.replace(before, after)
        blocks = self.blocks | {bad_root: changed}
        self.verifier.admit(self.root, self.blocks)
        with self.assertRaises(InvalidRoot):
            self.verifier.admit(bad_root, blocks)
        for case, error in (("get-first-null", InvalidRoot), ("get-middle", RootNotAdmitted)):
            request, proof = self.case(case)
            del proof[self.root]
            proof[bad_root] = changed
            with self.assertRaises(error):
                self.verifier.verify(request.replace(self.root, bad_root), proof)

    def test_runtime_gas_exhaustion_inside_query(self):
        request, proof = self.case("range-cross-leaves")
        self.verifier.admit(self.root, self.blocks)
        with self.assertRaisesRegex(GasExhausted, "^query$"):
            self.verifier.verify(request, proof, gas=50_000)

    def test_invalid_arguments_and_resource_limits(self):
        request, proof = self.case("get-middle")
        self.verifier.admit(self.root, self.blocks)
        # Encode the same array length in a non-minimal CBOR representation.
        for args in (b"\x98\x03" + request[1:], request + b"\xf6"):
            with self.assertRaises(InvalidRequest):
                self.verifier.verify(args, proof)
        for args, supplied, gas in (
            (b"0" * (MAX_REQUEST + 1), {}, 0),
            (request, {self.root: b"0" * MAX_INPUT}, 0),
            (request, {str(i).encode(): b"" for i in range(MAX_BLOCKS + 1)}, 0),
            (request, proof, MAX_GAS + 1),
        ):
            with self.assertRaises(BudgetExceeded):
                self.verifier.verify(args, supplied, gas=gas)

    def test_changed_module_cannot_run(self):
        with self.assertRaises(ModuleMismatch):
            Verifier(self.wasm + b"!")


if __name__ == "__main__":
    ReplayTests.fixture = Path(sys.argv.pop(1))
    unittest.main(verbosity=2)
