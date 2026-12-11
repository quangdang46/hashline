# workflow benchmark results

Date: 2026-12-11 13:19:22
Commit: `63eb15e`
Build: current working tree
Input: `workflow-results-2026-12-11-13-19-14.jsonl`

## Summary by workflow

### hashline_workflow
- Correct outcome rate: 100.0%
- Intended edit success rate: 60.0%
- Safe rejection rate: 40.0%
- Unsafe wrong edits: 0
- Mean of scenario median durations: 159.043 ms
- Mean commands: 2.00
- Mean estimated tokens processed: 232218.2

### naive_replace_workflow
- Correct outcome rate: 60.0%
- Intended edit success rate: 60.0%
- Safe rejection rate: 20.0%
- Unsafe wrong edits: 3
- Mean of scenario median durations: 3.537 ms
- Mean commands: 1.00
- Mean estimated tokens processed: 134983.4

## Scenario comparison

| Scenario | Expected behavior | hashline outcome | naive outcome | hashline ms | naive ms |
|---|---|---|---|---:|---:|
| `exact_match_single_edit` | edit_expected_target | edited expected target | edited expected target | 180.562 | 1.404 |
| `surrounding_drift_single_edit` | edit_expected_target | edited expected target | edited expected target | 158.748 | 12.980 |
| `target_drift_single_edit` | safe_rejection | safe rejection | safe rejection | 188.177 | 1.154 |
| `duplicate_target_single_edit` | edit_expected_target | edited expected target | unsafe wrong edit | 98.431 | 0.958 |
| `line_shift_single_edit` | safe_rejection | safe rejection | edited expected target | 169.296 | 1.187 |

## Key takeaways

- This workflow benchmark measures end-to-end outcomes, not just primitive throughput.
- Safe stale/ambiguity rejections are reported separately from successful edits and unsafe wrong writes.
- Command count and estimated tokens processed show how expensive a workflow is to drive, not merely how fast one operation is in isolation.
- Use `edit_bench.md` for hot-path throughput and phase attribution; use this report for workflow correctness and operator trust.

## Update instructions

1. Run `python3 benchmark/run_workflows.py`.
2. Run `python3 benchmark/analyze_workflows.py <result-jsonl>`.
3. Review the diff in `bench-results/workflow_bench.md`.
4. Keep the dated snapshot if you want a historical record.

