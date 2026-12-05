"""Pure comparison of two saved runs (docs/CONTEXT.md → Run comparison)."""

from __future__ import annotations

from caliper.schema.results import (
    RunComparison,
    RunMeta,
    RunResults,
    SkillDriftRecord,
    TaskComparison,
    TaskResult,
    UsageTotals,
)


class IncomparableRunsError(ValueError):
    """Two runs cannot be diffed at all — refused rather than warned about."""


def _drift(a: RunResults, b: RunResults) -> list[SkillDriftRecord]:
    b_by_name = {snap.name: snap for snap in b.skill_snapshots if snap.name}
    records: list[SkillDriftRecord] = []
    for a_snap in a.skill_snapshots:
        b_snap = b_by_name.get(a_snap.name)
        if not (b_snap and a_snap.name and (a_snap.files or b_snap.files)):
            continue
        if a_snap.content_digest == b_snap.content_digest:
            continue
        kind = "git" if "git" in (a_snap.source_kind, b_snap.source_kind) else "path"
        a_ref = (a_snap.git_sha or a_snap.content_digest)[:7]
        b_ref = (b_snap.git_sha or b_snap.content_digest)[:7]
        records.append(
            SkillDriftRecord(
                name=a_snap.name, source_kind=kind, a_ref=a_ref, b_ref=b_ref
            )
        )
    return records


def _check_era(a: RunMeta, b: RunMeta) -> None:
    if a.era == b.era:
        return
    labels = {None: "pre-install-and-discover (force-loaded)"}
    raise IncomparableRunsError(
        "Runs were produced under different loading disciplines:\n"
        f"  A: {labels.get(a.era, a.era)}\n  B: {labels.get(b.era, b.era)}\n\n"
        "Re-run the older side to compare."
    )


def _may_have_customizations(run: RunMeta) -> bool:
    return run.user_customizations and run.loaded_user_customizations != []


def _customization_warnings(a: RunMeta, b: RunMeta) -> tuple[str | None, str | None]:
    mismatch: str | None = None
    a_names, b_names = a.loaded_user_customizations, b.loaded_user_customizations
    if a.user_customizations != b.user_customizations:
        side, other = ("A", "B") if a.user_customizations else ("B", "A")
        mismatch = (
            f"only {side} loaded user customizations — re-run {side} with "
            f"--no-user-customizations to match {other}"
        )
    elif (
        a.user_customizations
        and a_names is not None
        and b_names is not None
        and set(a_names) != set(b_names)
    ):
        mismatch = (
            f"different user customizations: {a_names or ['(none)']} vs "
            f"{b_names or ['(none)']} — re-run both with --no-user-customizations "
            "for a portable comparison"
        )
    cross: str | None = None
    if a.backend != b.backend and (
        _may_have_customizations(a) or _may_have_customizations(b)
    ):
        cross = (
            f"different backends ({a.backend} vs {b.backend}) with user customizations — "
            "re-run both with --no-user-customizations for a harness comparison"
        )
    return mismatch, cross


def _judge_warning(a: RunResults, b: RunResults) -> str | None:
    if None in (a.run.judge_backend, b.run.judge_backend) or not all(
        any(
            att.judge_seconds is not None
            for task in run.task_results
            for att in task.attempts
        )
        for run in (a, b)
    ):
        return None
    a_lbl, b_lbl = (
        f"{meta.judge_backend}:{meta.judge_model}{'@' + meta.judge_effort if meta.judge_effort else ''}"
        if meta.judge_model
        else f"{meta.judge_backend}{'@' + meta.judge_effort if meta.judge_effort else ''} (default model)"
        for meta in (a.run, b.run)
    )
    if a_lbl == b_lbl:
        return None
    return (
        f"different judges: {a_lbl} vs {b_lbl} — "
        "re-run with the same --judge-model for a like-for-like comparison"
    )


def _group_by_name(tasks: list[TaskResult]) -> dict[str, list[TaskResult]]:
    by_name: dict[str, list[TaskResult]] = {}
    for task in tasks:
        by_name.setdefault(task.task_name, []).append(task)
    return by_name


def _diff_metric(a_val: float | None, b_val: float | None) -> tuple[float | None, bool]:
    return (
        (None, False)
        if a_val is None or b_val is None
        else (b_val - a_val, b_val < a_val)
    )


def _match_tasks(
    a_tasks: list[TaskResult], b_tasks: list[TaskResult]
) -> tuple[list[TaskComparison], list[str], list[str]]:
    a_by, b_by = _group_by_name(a_tasks), _group_by_name(b_tasks)
    matched: list[TaskComparison] = []
    for name, a_group in a_by.items():
        for a_task, b_task in zip(a_group, b_by.get(name, ()), strict=False):
            delta, reg = _diff_metric(a_task.score, b_task.score)
            act_delta, act_reg = _diff_metric(
                a_task.activation_score, b_task.activation_score
            )
            matched.append(
                TaskComparison(
                    task_name=name,
                    a_score=a_task.score,
                    b_score=b_task.score,
                    delta=delta,
                    regression=reg,
                    a_outcomes=[att.outcome for att in a_task.attempts],
                    b_outcomes=[att.outcome for att in b_task.attempts],
                    a_activation=a_task.activation_score,
                    b_activation=b_task.activation_score,
                    activation_delta=act_delta,
                    activation_regression=act_reg,
                )
            )
    unmatched_a = [
        name for name, grp in a_by.items() for _ in grp[len(b_by.get(name, ())) :]
    ]
    unmatched_b = [
        name for name, grp in b_by.items() for _ in grp[len(a_by.get(name, ())) :]
    ]
    return matched, unmatched_a, unmatched_b


def _is_exact_cut(full: list[str], cut: list[str], removed: list[str]) -> bool:
    full_set, removed_set = set(full), set(removed)
    return removed_set <= full_set and set(cut) == full_set - removed_set


def _ablation_labels(
    a_run: RunMeta, a_nb: list[str], b_run: RunMeta, b_nb: list[str]
) -> tuple[str, str] | None:
    if bool(a_run.ablated) == bool(b_run.ablated):
        return None
    sides = ((a_run, a_nb), (b_run, b_nb))
    (cut_run, cut_nb), (full_run, full_nb) = sides if a_run.ablated else sides[::-1]
    if not _is_exact_cut(full_nb, cut_nb, cut_run.ablated_skills):
        return None
    cut_mcp, full_mcp = cut_run.mcp_servers, full_run.mcp_servers
    if (
        cut_mcp is not None
        and full_mcp is not None
        and not _is_exact_cut(full_mcp, cut_mcp, cut_run.ablated_servers)
    ):
        return None
    bare = not cut_nb and cut_mcp == [] and not _may_have_customizations(cut_run)
    subject = ", ".join(sorted(cut_run.ablated))
    cut_label = "without any skills or servers" if bare else f"without {subject}"
    full_label = f"with {subject}"
    return (cut_label, full_label) if a_run.ablated else (full_label, cut_label)


def diff_runs(a: RunResults, b: RunResults) -> RunComparison:
    """Diff two saved runs (A vs B), matching tasks by ``task_name``."""
    _check_era(a.run, b.run)
    a_run, b_run = a.run, b.run
    a_skills = [snap.name for snap in a.skill_snapshots if snap.name]
    b_skills = [snap.name for snap in b.skill_snapshots if snap.name]
    a_nb, b_nb = sorted(a_skills), sorted(b_skills)
    matched, unmatched_a, unmatched_b = _match_tasks(a.task_results, b.task_results)

    spec_mismatch, k_mismatch = a_run.spec != b_run.spec, a_run.k != b_run.k
    custom_warn, cross_warn = _customization_warnings(a_run, b_run)
    labels = None if custom_warn else _ablation_labels(a_run, a_nb, b_run, b_nb)
    a_label, b_label = labels or (None, None)
    nb_mismatch = labels is None and a_nb != b_nb
    a_mcp, b_mcp = a_run.mcp_servers, b_run.mcp_servers
    mcp_mismatch = (
        labels is None
        and a_mcp is not None
        and b_mcp is not None
        and set(a_mcp) != set(b_mcp)
    )
    interrupted = [
        side for side, meta in (("A", a_run), ("B", b_run)) if meta.interrupted
    ]
    # Warn on drifted git sources only (docs/adr/0017).
    skill_drift = _drift(a, b)
    judge_warn = _judge_warning(a, b)

    guarded = (
        (spec_mismatch, f"comparing different specs: {a_run.spec} vs {b_run.spec}"),
        (
            k_mismatch,
            f"A ran k={a_run.k}, B ran k={b_run.k} — success rates still compare; pass@k and pass^k don't",
        ),
        (
            bool(interrupted),
            f"{' and '.join(interrupted)} stopped before every attempt ran — shallower sample",
        ),
        (
            nb_mismatch,
            f"different skill neighbourhoods: {a_nb or ['(none)']} vs {b_nb or ['(none)']}",
        ),
        (
            mcp_mismatch,
            f"different MCP servers configured: {a_mcp or ['(none)']} vs {b_mcp or ['(none)']}",
        ),
    )
    warnings = [msg for flag, msg in guarded if flag]
    if active_custom := cross_warn or custom_warn:
        warnings.append(active_custom)
    warnings.extend(rec.message for rec in skill_drift if rec.source_kind == "git")
    if judge_warn:
        warnings.append(judge_warn)

    return RunComparison(
        a=a_run,
        b=b_run,
        a_label=a_label,
        b_label=b_label,
        a_skills=a_skills,
        b_skills=b_skills,
        matched=matched,
        unmatched_a=unmatched_a,
        unmatched_b=unmatched_b,
        k_mismatch=k_mismatch,
        spec_mismatch=spec_mismatch,
        neighbourhood_mismatch=nb_mismatch,
        mcp_mismatch=mcp_mismatch,
        user_customizations_mismatch=custom_warn is not None,
        cross_backend_user_customizations=cross_warn is not None,
        judge_mismatch=judge_warn is not None,
        skill_drift=skill_drift,
        warnings=warnings,
        a_usage=UsageTotals.from_task_results(a.task_results),
        b_usage=UsageTotals.from_task_results(b.task_results),
    )
