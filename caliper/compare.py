"""Pure comparison of two saved runs (docs/CONTEXT.md → Run comparison)."""

from __future__ import annotations

from collections import defaultdict

from caliper.schema import results as rs


# Two runs cannot be diffed at all — refused rather than warned about.
class IncomparableRunsError(ValueError): ...


def _has_custom(run: rs.RunMeta) -> bool:
    return run.user_customizations and run.loaded_user_customizations != []


def _judge_label(meta: rs.RunMeta) -> str:
    eff = f"@{meta.judge_effort}" if meta.judge_effort else ""
    tail = f":{meta.judge_model}{eff}" if meta.judge_model else f"{eff} (default model)"
    return f"{meta.judge_backend}{tail}"


def _match_tasks(
    a_tasks: list[rs.TaskResult], b_tasks: list[rs.TaskResult]
) -> tuple[list[rs.TaskComparison], list[str], list[str]]:
    a_by: dict[str, list[rs.TaskResult]] = defaultdict(list)
    b_by: dict[str, list[rs.TaskResult]] = defaultdict(list)
    for bucket, tasks in ((a_by, a_tasks), (b_by, b_tasks)):
        for task in tasks:
            bucket[task.task_name].append(task)
    matched: list[rs.TaskComparison] = []
    for name, a_group in a_by.items():
        for a_task, b_task in zip(a_group, b_by.get(name, ()), strict=False):
            a_sc, b_sc = a_task.score, b_task.score
            a_ac, b_ac = a_task.activation_score, b_task.activation_score
            delta = None if a_sc is None or b_sc is None else b_sc - a_sc
            act_delta = None if a_ac is None or b_ac is None else b_ac - a_ac
            matched.append(
                rs.TaskComparison(
                    task_name=name,
                    a_score=a_sc,
                    b_score=b_sc,
                    delta=delta,
                    regression=delta is not None and delta < 0,
                    a_outcomes=a_task.outcomes,
                    b_outcomes=b_task.outcomes,
                    a_activation=a_ac,
                    b_activation=b_ac,
                    activation_delta=act_delta,
                    activation_regression=act_delta is not None and act_delta < 0,
                )
            )
    unmatched_a, unmatched_b = (
        [name for name, grp in left.items() for _ in grp[len(right.get(name, ())) :]]
        for left, right in ((a_by, b_by), (b_by, a_by))
    )
    return matched, unmatched_a, unmatched_b


def _ablation_labels(
    a_run: rs.RunMeta, a_nb: list[str], b_run: rs.RunMeta, b_nb: list[str]
) -> tuple[str, str] | None:
    if bool(a_run.ablated) == bool(b_run.ablated):
        return None
    sides = ((a_run, a_nb), (b_run, b_nb))
    (cut_run, cut_nb), (full_run, full_nb) = sides if a_run.ablated else sides[::-1]

    cut_mcp, full_mcp = cut_run.mcp_servers, full_run.mcp_servers
    checks = [(full_nb, cut_nb, cut_run.ablated_skills)]
    if cut_mcp is not None and full_mcp is not None:
        checks.append((full_mcp, cut_mcp, cut_run.ablated_servers))
    for full, cut, rem in checks:
        if not (set(rem) <= set(full) and set(cut) == set(full) - set(rem)):
            return None
    bare = not cut_nb and cut_mcp == [] and not _has_custom(cut_run)
    subject = ", ".join(sorted(cut_run.ablated))
    cut_lbl = "without any skills or servers" if bare else f"without {subject}"
    pair = (cut_lbl, f"with {subject}")
    return pair if a_run.ablated else (pair[1], pair[0])


def diff_runs(a: rs.RunResults, b: rs.RunResults) -> rs.RunComparison:
    """Diff two saved runs (A vs B), matching tasks by ``task_name``."""
    a_run, b_run = a.run, b.run
    if a_run.era != b_run.era:
        old = "pre-install-and-discover (force-loaded)"
        msg = f"Runs were produced under different loading disciplines:\n  A: {a_run.era or old}\n  B: {b_run.era or old}\n\nRe-run the older side to compare."
        raise IncomparableRunsError(msg)

    a_skills = [snap.name for snap in a.skill_snapshots if snap.name]
    b_skills = [snap.name for snap in b.skill_snapshots if snap.name]
    a_nb, b_nb = sorted(a_skills), sorted(b_skills)
    matched, unmatched_a, unmatched_b = _match_tasks(a.task_results, b.task_results)
    a_usage, b_usage = a.usage, b.usage

    flag, none = "--no-user-customizations", ["(none)"]
    custom_warn: str | None = None
    a_names = a_run.loaded_user_customizations
    b_names = b_run.loaded_user_customizations
    both_known = a_names is not None and b_names is not None
    if a_run.user_customizations != b_run.user_customizations:
        side, other = ("A", "B") if a_run.user_customizations else ("B", "A")
        custom_warn = f"only {side} loaded user customizations — re-run {side} with {flag} to match {other}"
    elif a_run.user_customizations and both_known and set(a_names) != set(b_names):
        custom_warn = f"different user customizations: {a_names or none} vs {b_names or none} — re-run both with {flag} for a portable comparison"
    cross_warn: str | None = None
    if a_run.backend != b_run.backend and (_has_custom(a_run) or _has_custom(b_run)):
        cross_warn = f"different backends ({a_run.backend} vs {b_run.backend}) with user customizations — re-run both with {flag} for a harness comparison"

    spec_mismatch, k_mismatch = a_run.spec != b_run.spec, a_run.k != b_run.k
    labels = None if custom_warn else _ablation_labels(a_run, a_nb, b_run, b_nb)
    a_label, b_label = labels or (None, None)
    nb_mismatch = labels is None and a_nb != b_nb
    a_mcp, b_mcp = a_run.mcp_servers, b_run.mcp_servers
    both_mcp = a_mcp is not None and b_mcp is not None
    mcp_mismatch = labels is None and both_mcp and set(a_mcp) != set(b_mcp)
    stopped = [side for side, meta in (("A", a_run), ("B", b_run)) if meta.interrupted]

    b_by = {snap.name: snap for snap in b.skill_snapshots if snap.name}
    skill_drift: list[rs.SkillDriftRecord] = []
    for left in a.skill_snapshots:
        if not (left.name and (right := b_by.get(left.name))):
            continue
        a_dig, b_dig = left.content_digest, right.content_digest
        if not (left.files or right.files) or a_dig == b_dig:
            continue
        kind = "git" if "git" in (left.source_kind, right.source_kind) else "path"
        a_ref, b_ref = (left.git_sha or a_dig)[:7], (right.git_sha or b_dig)[:7]
        rec = rs.SkillDriftRecord(
            name=left.name, source_kind=kind, a_ref=a_ref, b_ref=b_ref
        )
        skill_drift.append(rec)

    judge_warn: str | None = None
    judged = a_usage.judged_attempts and b_usage.judged_attempts
    if judged and None not in (a_run.judge_backend, b_run.judge_backend):
        a_judge, b_judge = _judge_label(a_run), _judge_label(b_run)
        if a_judge != b_judge:
            judge_warn = f"different judges: {a_judge} vs {b_judge} — re-run with the same --judge-model for a like-for-like comparison"

    warnings: list[str] = []
    add = warnings.append
    if spec_mismatch:
        add(f"comparing different specs: {a_run.spec} vs {b_run.spec}")
    if k_mismatch:
        msg = f"A ran k={a_run.k}, B ran k={b_run.k} — success rates still compare; pass@k and pass^k don't"
        add(msg)
    if stopped:
        who = " and ".join(stopped)
        add(f"{who} stopped before every attempt ran — shallower sample")
    if nb_mismatch:
        add(f"different skill neighbourhoods: {a_nb or none} vs {b_nb or none}")
    if mcp_mismatch:
        add(f"different MCP servers configured: {a_mcp or none} vs {b_mcp or none}")
    if active := cross_warn or custom_warn:
        add(active)
    # Warn on drifted git sources only (docs/adr/0017).
    warnings.extend(rec.message for rec in skill_drift if rec.source_kind == "git")
    if judge_warn:
        add(judge_warn)

    return rs.RunComparison(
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
        a_usage=a_usage,
        b_usage=b_usage,
    )
