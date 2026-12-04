#!/usr/bin/env python3
"""Exercise the contributor-facing Cargo boundary rules with real manifests."""
import json
from pathlib import Path
import tempfile
import unittest

from check_crate_boundaries import check, read_metadata


class CrateBoundaries(unittest.TestCase):
    def setUp(self):
        self.temporary = tempfile.TemporaryDirectory()
        self.addCleanup(self.temporary.cleanup)
        self.root = Path(self.temporary.name)
        self.members = []
        self.package("engine", "hermes-engine", 'model = { package = "hermes-engine-model", path = "../engine-model" }')
        self.package("engine-model", "hermes-engine-model")
        self.package("library", "hermes-library", 'model = { package = "hermes-storage-model", path = "../storage-model" }')
        self.package("storage-model", "hermes-storage-model")
        self.package("gateway", "hermes-gateway", 'matrix = { package = "hermes-matrix-plugin", path = "../plugins/matrix" }')
        self.package("gateway/core", "hermes-gateway-core")
        self.package("plugins/matrix", "hermes-matrix-plugin", 'core = { package = "hermes-gateway-core", path = "../../gateway/core" }\nhermes-matrix-protocol = { path = "protocol" }')
        self.package("plugins/matrix/protocol", "hermes-matrix-protocol")
        self.package("plugins/slack", "hermes-slack-plugin")
        self.package("telegram", "hermes-telegram", 'engine = { package = "hermes-engine", path = "../engine" }')
        self.members_written()

    def members_written(self):
        (self.root / "Cargo.toml").write_text(
            f'[workspace]\nmembers = {json.dumps(self.members)}\nresolver = "2"\n',
            encoding="utf-8",
        )

    def package(self, directory, name, dependencies=""):
        self.members.append(f"crates/{directory}")
        package = self.root / "crates" / directory
        (package / "src").mkdir(parents=True, exist_ok=True)
        (package / "src" / "lib.rs").write_text("pub struct Fixture;\n", encoding="utf-8")
        (package / "Cargo.toml").write_text(
            f'[package]\nname = "{name}"\nversion = "0.1.0"\nedition = "2024"\n\n[dependencies]\n{dependencies}\n',
            encoding="utf-8",
        )

    def append(self, directory, declaration):
        with (self.root / "crates" / directory / "Cargo.toml").open("a", encoding="utf-8") as manifest:
            manifest.write(declaration + "\n")

    def findings(self):
        return check(read_metadata(self.root))[2]

    def test_allows_new_adapter_and_foundation_crates(self):
        self.assertEqual(self.findings(), [])

    def test_rejects_transitive_and_peer_coupling(self):
        self.append("storage-model", 'transport = { package = "hermes-telegram", path = "../telegram", optional = true }')
        self.append("plugins/matrix", '\n[target.\'cfg(windows)\'.build-dependencies]\nslack = { package = "hermes-slack-plugin", path = "../slack" }')
        self.assertEqual(self.findings(), [
            "Foundation reaches an integration: hermes-library -> hermes-storage-model -> hermes-telegram",
            "Gateway core or adapter reaches a stock adapter or assembly: hermes-matrix-plugin -> hermes-slack-plugin",
        ])

    def test_launcher_and_provider_stay_outside_the_adapter_graph(self):
        self.package("providers/cliproxyapi", "hermes-cliproxyapi-plugin")
        self.package("providers/cliproxyapi-launcher", "hermes-cliproxyapi-launcher", 'gateway = { package = "hermes-gateway", path = "../../gateway", optional = true }')
        self.members_written()
        self.assertEqual(self.findings(), [])
        self.append("plugins/slack", 'launcher = { package = "hermes-cliproxyapi-launcher", path = "../../providers/cliproxyapi-launcher" }')
        self.append("plugins/slack", 'provider = { package = "hermes-cliproxyapi-plugin", path = "../../providers/cliproxyapi" }')
        findings = self.findings()
        self.assertIn(
            "Gateway core or adapter reaches a stock adapter or assembly: hermes-slack-plugin -> hermes-cliproxyapi-launcher",
            findings,
        )
        self.assertIn(
            "Gateway core or adapter reaches a concrete provider: hermes-slack-plugin -> hermes-cliproxyapi-plugin",
            findings,
        )

    def test_a_concrete_provider_stays_below_the_assemblies(self):
        self.package("providers/cliproxyapi", "hermes-cliproxyapi-plugin")
        self.members_written()
        self.append("providers/cliproxyapi", 'gateway = { package = "hermes-gateway", path = "../../gateway" }')
        self.append("providers/cliproxyapi", 'slack = { package = "hermes-slack-plugin", path = "../../plugins/slack" }')
        findings = self.findings()
        self.assertIn("Concrete provider reaches an integration or assembly: hermes-cliproxyapi-plugin -> hermes-gateway", findings)
        self.assertIn("Concrete provider reaches an integration or assembly: hermes-cliproxyapi-plugin -> hermes-slack-plugin", findings)

    def test_skips_test_only_direction_and_checks_python_aliases(self):
        self.append("library", '\n[dev-dependencies]\ntelegram = { package = "hermes-telegram", path = "../telegram" }')
        self.assertEqual(self.findings(), [])
        self.append("library", 'python-ffi = { package = "pyo3", version = "0.30" }')
        self.assertEqual(self.findings(), ["hermes-library: only hermes-python-host can declare pyo3"])


if __name__ == "__main__":
    unittest.main()
