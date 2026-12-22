import sys
from pathlib import Path

# Make scripts/ importable as plain modules in tests.
sys.path.insert(0, str(Path(__file__).resolve().parents[2] / "scripts"))
