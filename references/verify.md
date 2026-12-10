# 셀 종류와 항목 단위 검증 (`verify`)

대규모 시험 묶음을 항목(item)과 실행 팔(arm) 단위로 계획·실행·재사용·회수하는 규칙이다. 기존 묶음 `checks[]` 동작과 함께 쓰거나, `run.plan`을 선언한 `verify` 셀로 `gate run`에 직접 연결한다.

## 셀 종류 (`type`)

`cells[].type`은 다음 네 값 중 하나다.

| 종류 | 용도 |
|---|---|
| `build` | 코드·문서·설정을 바꾸는 일반 작업 |
| `verify` | 기능·회귀 검증(묶음 `checks` 또는 항목 단위 `run.plan`) |
| `diagnose` | 원인 조사·재현·분석 |
| `measure` | 성능·지표 측정 |

- `campaign.json` 최상위 `"type_enforced"`(불리언, 기본 `false`)가 `true`이면 모든 cell에 `type`이 있어야 한다. 신규 `_template/campaign.json`은 `"type_enforced": true`이고 뼈대 cell의 `type`은 `"build"`다.
- `type_enforced`를 적지 않은 기존 `schema_version: 2` 인스턴스는 하위 호환을 그대로 유지한다.

### 셀 종류 명령과 모순 검증

- **`cell add <spec.json>`**: `spec.type`이 있으면 4종 허용값을 검사하고(위반 시 종료 2), `type_enforced: true`인데 비어 있으면 `cell-type-required`(종료 2)로 거절한다. `cell-add` 사건에 `type`(있을 때)을 남긴다.
- **`type set <cell> <type> --reason <사유>`**: 대상 cell의 `type`을 바꾸고 아래 모순 목록을 검사한 뒤 `cell-type-set`(`cell`, `from`, `to`, `reason`) 사건을 남긴다.
- **`type backfill [--apply]`**: `type`이 비어 있는 cell을 분류한다. 기본은 dry-run으로 제안 JSON만 출력하고, `--apply`를 주면 모호하지 않은 `proposed`만 반영하고 `type-backfill` 사건을 남긴다.
  - `run.kind == "measure"`(단, `run.plan` 없음) → `measure`
  - `run.kind == "functional"` 또는 `run.plan` 존재 → `verify`
  - `run` 없음이며 이름이 진단형 패턴(`(^|[-_])(diag|diagnose|debug|probe|investigate)([-_]|$)`, 대소문자 무시)이 아님 → `build`
  - 진단형 이름이나 모호한 `run`은 자동 배정하지 않고 `review_candidates`로 반환한다.
- **닫힌 모순 목록 (`cell-type-contradiction`)**: 실행기와 `check_campaign`이 같은 세 조건을 거절한다.
  1. `type == "verify"`인데 `run`도 없고 소속 묶음의 `checks`도 비어 있다.
  2. `type == "measure"`인데 `run`이 존재하며 `run.kind != "measure"`이거나 `run.plan`이 있다.
  3. `type == "diagnose"`인데 `run.plan`이 있다.

## 항목 단위 시험 계획 (`verify plan`)

`verify plan`은 `type == "verify"`인 cell(또는 `type_enforced`가 `false`이고 `type` 미지정이며 `run.plan`이 선언된 구형 cell)만 허용한다. 그 밖은 `cell-not-verify`(종료 1)로 거절한다.

```bash
pm verify plan <cell> [--full --reason <사유>] [--overlay-ref <경로>] \
  [--source-commit <rev>] [--harness-commit <rev>]
```

### `cells[].run` 선언 구조

```json
{
  "kind": "functional",
  "cmd": "<선택: 로컬 러너 명령>",
  "timeout_s": 1800,
  "plan": {
    "catalog": "<target.root 기준 상대 경로 또는 절대 경로>",
    "layer": "<선택: 문자열>",
    "version": "<선택: 문자열>",
    "source_commit": "<target.root Git rev, 기본 HEAD>",
    "harness_commit": "<카탈로그·하네스 Git rev, 기본 source_commit>",
    "deps_root": "<선택: 3단 폴백 대상 저장소 상대 디렉터리>",
    "harness_paths": ["<선택: 시험 하네스 파일/폴더 경로>"],
    "materials": ["<선택: 추가 시험 재료 경로>"],
    "common_axes": {"<축>": "<값 또는 필터 목록>"},
    "axis_filters": {"<카탈로그 필드>": "<common_axes 키 또는 허용값 목록>"},
    "arms": [{"arm": "<팔 id>", "axes": {"<축>": "<값>"}}],
    "overlay_ref": "<선택: 디렉터리 또는 .tar/.tar.gz/.tgz 경로>",
    "overlay_ignore_fields": {"<오버레이 상대경로.json>": ["<키 또는 점경로>"]},
    "pass_equivalents": ["<선택: PASS 동등 결과 문자열>"],
    "flaky": ["<item_id 또는 arm:item_id>"],
    "accepted": [
      {"item": "<id>", "axes": {"<축>": "<값>"}, "quote": "<사용자 원문>", "ref": "<plan 절>"}
    ]
  }
}
```

- `arms`를 생략하면 단일 팔 `[{"arm": "default", "axes": {}}]`을 쓴다.
- **카탈로그 형식**: JSON 배열 `[...]` 또는 `{"items": [...]}`. 상대 경로는 `git show <harness_commit>:<catalog>`를 먼저 읽고, 없으면 `target.root` 아래 파일을 읽는다. 각 항목은 비어 있지 않은 문자열 `id`가 필수이며, 선택적으로 `active`(기본 `true`), `layer`(문자열 또는 목록), `applies`(`"any"`, 문자열, 또는 목록), `test_code`(문자열 또는 경로 목록), `deps`(경로 목록), `flaky`(불리언) 및 `axis_filters` 대상 필드를 가질 수 있다.
- **항목 키(`item_key_sha256`)**: `{id, axes, catalog_item, test_code, harness, materials}`만 포함한다. `axes`는 `common_axes`(목록형 `axis_filters` 수집 키 제외)에 `arm.axes`를 병합한 값이고, `test_code`·`harness`·`materials`는 `harness_commit` 시점의 Git 객체 ID 맵이다. 호스트·드라이버 같은 환경 요동 값은 키에서 빼고 영수증 `env`에만 적는다.

### 처분(Disposition) 결정 순서

팔 × 선택된 카탈로그 항목마다 위에서부터 처음 맞는 규칙을 적용한다. 각 행의 `why`는 최대 3건만 적는다.

1. `--full --reason <사유>` 지정 → `run` (`forced-full: <사유>`).
2. `catalog_item.flaky == true` 또는 `plan.flaky`에 `<id>`·`<arm>:<id>` 일치 → `flaky-run` (`flaky-marked`).
3. 같은 `(arm, item_id, item_key_sha256)`의 유효한(무효화되지 않았고 `extra`가 아닌) 최신 이전 항목 결과가 없음 → `run` (`no-prior-result`).
4. 이전 결과가 `ERROR`이거나 `PASS`·`FAIL`·`pass_equivalents` 밖 → `run` (`prior-error`).
5. **오버레이 비교**(`overlay_ref` 또는 `--overlay-ref`가 있을 때): 디렉터리나 `.tar`/`.tar.gz`/`.tgz` 내부를 파일별로 비교한다. `overlay_ignore_fields`에 적은 JSON 파일은 지정한 키·점경로를 뺀 정규화 JSON으로 비교하고, 일반·바이너리 파일은 양쪽 원본이 모두 있으면 직접 바이트 비교, 이전 원본이 없는 캐시 비교에는 `git hash-object` 객체 ID로 비교한다. 차이가 있으면 `run` (`overlay-changed: <경로>`).
6. **관련 코드 변동 3단 판별**(`origin_source_commit` vs `source_commit`):
   - 두 커밋이 같으면 미변동.
   - **1단(줄 단위 실측 커버리지)**: 이전 영수증의 커버리지 sidecar에 `<arm>::<item_id>`가 `status == "complete"`로 있으면 `git diff -U0 <prev> <curr>`(`deps_root`가 있으면 그 아래로 제한)를 계산한다. 신규(`A`)·삭제(`D`) 파일이 있으면 보수적으로 `run` (`file-added-or-deleted: <경로>`). 수정(`M`/`R`) 파일은 old측 변경 줄범위(순수 삽입 `old_count == 0`은 `old_start`와 `old_start + 1` 인접 줄 포함)와 실행 줄집합의 교집합이 비어 있지 않으면 `run` (`covered-line: <경로>:<줄>`). 교집합이 비면 미변동.
   - **2단(카탈로그 `deps`)**: 커버리지가 없거나 불완전하고 항목에 `deps`가 있으면 각 경로의 두 커밋 Git 객체 ID를 비교한다. 하나라도 다르거나 조회 불가면 `run` (`dep-changed: <경로>`).
   - **3단(`deps_root` 전체)**: `deps`도 없고 `deps_root`가 있으면 두 커밋의 `deps_root` Git tree ID를 비교한다. 다르면 `run` (`deps-root-changed: <deps_root>`).
   - 셋 다 없으면 `run` (`no-change-basis`).
7. 미변동이면 이전 결과가 `PASS` 또는 `pass_equivalents`일 때 `reused`, `FAIL`일 때 `inherited-fail`.
8. 처분과 별개로 `plan.accepted`의 `(item, axes 부분집합)`이 일치하면 `{quote, ref}`를 덧씌운다.

### 계획 산출물

- `plans/<cell>/<n>/plan.json`: 전체 계획, 커밋, 팔 목록, 항목별 처분과 `counts`.
- `plans/<cell>/<n>/<arm>.items.json`: 그 팔에서 실제로 실행할 항목(`run`, `flaky-run`) 목록.
- `to_run`이 `0`이면 `reused_all: true`를 반환하며 실행을 생략하고 바로 `verify close`로 닫을 수 있다.

## 표준 결과 입력 형식 (`--out`)

`verify close`와 `receipts import`는 결과 루트 `<out>` 아래에서 팔별 파일을 읽는다. 팔이 하나뿐이면 `<out>/` 바로 아래 배치도 허용한다.

- **`<out>/<arm>/items.json`** (실행 항목이 있으면 필수):
  ```json
  {
    "env": {"host": "node-1", "runtime": "linux-x86_64"},
    "items": [
      {"item": "t-001", "result": "PASS"},
      {"item": "t-002", "result": "FAIL", "error": "assertion"}
    ]
  }
  ```
  최상위 배열 `[...]` 형식도 받으며 항목 식별자는 `item` 또는 `id`, `result`는 비어 있지 않은 문자열이다.
- **`<out>/<arm>/coverage.json`** (선택):
  ```json
  {
    "items": {
      "t-001": {
        "status": "complete",
        "files": {
          "src/engine.rs": [10, 11, 12, [20, 25]]
        }
      }
    }
  }
  ```
  `items`가 배열(`[{"item": "t-001", "status": "complete", "files": {...}}]`)이거나 최상위 객체가 바로 `<item_id>` 맵인 형식도 받는다. `status` 기본값은 `"complete"`이며, 영수증 sidecar(`receipts/<cell>/<n>.coverage.json`)에는 `<arm>::<item_id>` 키와 정렬·압축된 `[start, end]` 범위로 저장한다.
- **`<out>/<arm>/summary.json`** (선택): 임의 요약 통계 JSON 객체.
- **`<out>/<arm>/overlay`** (선택): 디렉터리 또는 `.tar`/`.tar.gz`/`.tgz` 파일.

## 결과 회수·색인·이력·입고

### `verify close`

```bash
pm verify close <cell> [--out <결과 루트>] --ref <실행 기록> [--plan <n>] \
  [--manifest <M> [--manifest-root <R>]] [--stats <J>] [--allow-extra]
```

- `--plan`을 생략하면 `<cell>`의 가장 최근 계획을 쓴다. 계획이 없으면 `no-verify-plan`(종료 1)으로 거절한다.
- **계획 밖 항목 거부**: 계획의 실행 대상 목록에 없는 항목이 결과에 있으면 기본으로 `unexpected-items`(종료 1)로 거절한다. `--allow-extra`를 주면 `extra_items`로 기록해 셀 결과 집계에는 반영하되 `reusable: false`로 재사용 근거에서 제외한다.
- **회수 시 오버레이 비교**: 계획에 `overlay_ref`가 없었고 회수 `<out>/<arm>/overlay`가 직전 영수증의 오버레이와 다르면 재사용 항목을 `ERROR`(`overlay-mismatch`)로 기록해 다음 계획이 다시 실행하게 한다.
- **셀 결과 집계**: `accepted`가 없는 `FAIL`(신규 또는 `inherited-fail`)이 하나라도 있으면 `FAIL` → 그렇지 않고 `accepted`가 없는 `ERROR`가 있으면 `ERROR` → 그 외(모두 `PASS`/`pass_equivalents` 또는 `accepted`)면 `PASS`.
- **산출물**: 항목 영수증 `receipts/<cell>/<n>.json`(`kind: "verify-items"`, `scope: "verify"`), 커버리지 sidecar `receipts/<cell>/<n>.coverage.json`(있을 때), 색인 `receipts-index.jsonl` 추가, `verify-close` 사건 기록.

### `index rebuild`와 `history`

- `pm index rebuild`: 모든 `receipts/*/*.json`을 정렬 순서로 읽어 `receipts-index.jsonl`을 결정론적으로 다시 만든다.
- `pm history --item <id> [--axis k=v]... [--cell <cell>]`: 색인(없으면 자동 재생성)에서 일치하는 항목 이력을 시간순으로 반환한다.

### `receipts import`

```bash
pm receipts import <cell> --out <결과 루트> --ref <실행 기록> \
  [--source-commit <rev>] [--harness-commit <rev>] \
  [--manifest <M> [--manifest-root <R>]]
```

- 과거 실행 결과를 `imported: true`, 커버리지 없음(`coverage_sidecar: null`)인 씨앗 영수증으로 입고하고 `receipts-index.jsonl`과 `receipts-import` 사건을 남긴다.
- `--manifest`를 주면 외부 러너가 생성한 표준 `sha256sum` 형식 매니페스트를 `--manifest-root`(기본은 매니페스트 부모 폴더) 기준으로 대조한다. 하나라도 다르거나 파일이 없으면 `manifest-mismatch`(종료 1)로 거절한다.

## `gate run` 연계

묶음에 취소되지 않은 `verify` 셀(`run.plan` 선언)이 있으면 `gate run <group>`은 선언한 `checks[]` 뒤에 `verify:<cell>` 항목을 함께 평가한다. 묶음의 `checks`가 비어 있어도 소속 `verify` 셀에 `run.plan`이 있으면 gate를 돌릴 수 있고, `check_campaign`의 `gate-not-proven`도 `verify:<cell>`의 통과 영수증(`kind == "verify-items"`, `result == "PASS"`)을 인정한다.

- **`run.cmd`가 선언된 셀**: `verify plan`을 만든 뒤 `reused_all`이면 즉시 `verify close`(`ref: "gate:<group>:reused-all"`)로 닫고, 실행할 항목이 있으면 `target.root`에서 아래 환경 변수와 함께 `run.cmd`를 실행해 `verify close`로 회수한다.
  - `PM_VERIFY_CELL`: cell 이름
  - `PM_VERIFY_PLAN`: `plan.json` 절대 경로
  - `PM_VERIFY_PLAN_DIR`: `<arm>.items.json`이 있는 계획 폴더 절대 경로
  - `PM_VERIFY_OUT`: 러너가 결과(`items.json`, `coverage.json` 등)를 쓸 출력 폴더 절대 경로
- **`run.cmd`가 없는 외부 러너 셀**: 현재 `source_commit`과 `harness_commit`이 일치하는 서 있는 최신 유효 `verify-items` 영수증을 gate 결과에 반영한다. 일치하는 영수증이 없으면 `ERROR`(`no-verify-receipt`)로 보고한다.
