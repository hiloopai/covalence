#!/usr/bin/env python3
"""Validate the published JSON Schema and retained database (CI/dev dependency).

Requires jsonschema==4.26.0. The exporter and viewer themselves need no package.
"""

import json
from pathlib import Path

from jsonschema import Draft202012Validator

ROOT = Path(__import__("os").environ.get("SILMARIL_ROOT", Path.cwd())).resolve()


def main():
    schema = json.loads((ROOT / "verification/schema/verification-database.schema.json").read_text())
    database = json.loads((ROOT / "verification/viewer/database.json").read_text())
    Draft202012Validator.check_schema(schema)
    Draft202012Validator(schema).validate(database)
    print(f"JSON Schema and {len(database['records'])} records validate; no theorem check")


if __name__ == "__main__":
    main()
