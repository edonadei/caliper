"""Saved run storage under a discovered results root (docs/adr/0021, docs/adr/0022)."""

from __future__ import annotations

from dataclasses import dataclass
from pathlib import Path

from caliper.schema.results import RunResults
from caliper.schema.spec import is_usable_spec_name, spec_name

CALIPER_DIR = ".caliper"
RESULTS_DIR = "results"
RUN_ID_FORMAT = "%Y-%m-%dT%H-%M-%SZ"


class UnreadableRun(Exception):
    def __init__(self, path: Path, cause: Exception) -> None:
        super().__init__(f"{path}: {cause}")
        self.path, self.cause = path, cause


class UnusableResultsRoot(Exception):
    pass


@dataclass(frozen=True)
class RunStore:
    root: Path = Path()

    @classmethod
    def discover(cls, start: Path | None = None) -> RunStore:
        start = (start or Path.cwd()).resolve()
        for directory in (start, *start.parents):
            if (directory / CALIPER_DIR).is_dir() or (directory / ".git").exists():
                return cls(directory)
        return cls(start)

    @property
    def caliper_dir(self) -> Path:
        return self.root / CALIPER_DIR

    @property
    def results_dir(self) -> Path:
        return self.caliper_dir / RESULTS_DIR

    def check(self) -> None:
        for path in (self.caliper_dir, self.results_dir):
            if path.exists() and not path.is_dir():
                raise UnusableResultsRoot(f"{path} is not a directory.")

    def spec_dir(self, spec: str) -> Path:
        return self.results_dir / spec

    def no_results(self, ref: str) -> str:
        path = Path(ref)
        if path.is_file() and path.suffix != ".json" and not ref.endswith(".eval.yaml"):
            return f"{ref} is not a results file."
        if not self.has_any_results():
            return f"No evaluation results under {self.root}."
        return f"No results found for {ref!r} under {self.root}"

    def has_any_results(self) -> bool:
        return self.results_dir.is_dir()

    def has_spec(self, spec: str) -> bool:
        return self.spec_dir(spec).is_dir()

    def save(self, results: RunResults) -> Path:
        if not is_usable_spec_name(results.run.spec):
            raise ValueError(f"invalid spec name {results.run.spec!r}")
        self.check()
        out_dir = self.spec_dir(results.run.spec)
        out_dir.mkdir(parents=True, exist_ok=True)
        payload = results.model_dump_json(indent=2)
        stamp = results.run.timestamp.strftime(RUN_ID_FORMAT)
        n = 1
        while True:
            out_file = out_dir / f"{stamp}{'' if n == 1 else f'-{n}'}.json"
            try:
                with out_file.open("x") as f:
                    f.write(payload)
                return out_file
            except FileExistsError:
                n += 1

    @staticmethod
    def load(path: Path) -> RunResults:
        try:
            return RunResults.model_validate_json(path.read_text())
        except Exception as exc:
            raise UnreadableRun(path, exc) from exc

    @staticmethod
    def spec_ref(ref: str) -> str:
        return spec_name(Path(ref)) if ref.endswith(".eval.yaml") else ref

    def resolve(self, spec_or_file: str, run: str | None = None) -> Path | None:
        path = Path(spec_or_file)
        if path.suffix != ".json":
            spec = self.spec_ref(spec_or_file)
            if not run:
                return self.latest(spec)
            path = self.spec_dir(spec) / f"{run}.json"
        return path if path.exists() else None

    def runs(self, spec: str) -> list[Path]:
        return sorted(self.spec_dir(spec).glob("*.json"), key=_run_order)

    def latest(self, spec: str) -> Path | None:
        return runs[-1] if (runs := self.runs(spec)) else None

    def specs(self) -> list[str]:
        self.check()
        dirs = self.results_dir.iterdir() if self.results_dir.exists() else ()
        return sorted(d.name for d in dirs if d.is_dir() and any(d.glob("*.json")))


def _run_order(path: Path) -> tuple[str, int]:
    stamp, sep, suffix = path.stem.rpartition("-")
    if sep and stamp.endswith("Z") and suffix.isdigit():
        return stamp, int(suffix)
    return path.stem, 1
