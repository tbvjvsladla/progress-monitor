# campaigns/ — 오래 걸리는 개선 작업의 2계층 기록

오래 걸리는 개선 작업을 항목(cell)으로 나누고, 각 항목이 단계(phase)를 밟게 한다. 항목은 검증 묶음(group)에 속하고, 검증은 묶음의 gate에서 한 번 돌린다. 항목의 상태와 사건을 대화 기억이 아니라 이 폴더의 파일에 둔다. 새 세션, 다른 하네스, 새 맥락의 수행자와 검토자가 파일만 읽고 이어갈 수 있게 하기 위해서다.

- 승인·문서·권한의 공통 규칙은 이 프로젝트의 규칙을 따른다. 캠페인이 그 규칙에 기대하는 최소 계약은 progress-monitor 스킬의 `references/contract.md`에 있다.
- 이 문서는 2계층의 **구조와 파일 형식**의 정본이다.
- **운영 규칙**(언제 무엇을 하는가: gate, 재사용, 단계 위임, 정체, 방향 조정)의 정본은 progress-monitor 스킬의 `SKILL.md`다(설치한 스킬 폴더, 예: `.claude/skills/progress-monitor/`). 캠페인을 수행할 때 그 스킬을 읽고 따른다.

## 언제 쓰는가

- 여러 세션에 걸쳐 오래 도는 개선 과업(Long Time E2E)에 쓴다. 짧은 과업은 1계층 문서만 쓴다.
- 캠페인을 열기 전에 1계층의 plan과 checklist가 있어야 한다(이름과 위치는 프로젝트가 정한다. 요구사항 인터뷰 기록이 있으면 함께 연결한다). plan이 범위, 검사와 기준, 검토 표시, 상한, 처음의 cell과 묶음을 정한다. cell의 분할과 묶음은 수행 중에 바뀔 수 있고 그때마다 사건으로 남는다.
- 1계층은 과업의 큰 범주(의도, 계획, 이력, 통합 검증과 수용)를 담는다. 항목별 상태와 사건은 여기에 두고 1계층 문서에 옮겨 적지 않는다.

## 구조

```
campaigns/
├─ README.md           이 문서 (추적)
├─ _template/          뼈대 (추적)
├─ ACTIVE              활성 인스턴스 이름 목록, 한 줄에 하나 (비추적). 모두 닫히거나 일시정지되면 지운다
├─ .lock               루트 잠금(ACTIVE, _sessions.json, _resources/, _coord/ 보호. 인스턴스 .lock보다 먼저 잡는다)
├─ _sessions.json      1세션 1캠페인 원장(bindings, delegates, fenced) (비추적)
├─ _resources/         공유 자원 임대 원장(<자원>.lease.json) (비추적)
├─ _coord/             캠페인 간 조정 결정 원장(decisions.jsonl, 추가만) (비추적)
└─ <camp-id>/          인스턴스 (비추적)
   ├─ campaign.json    선언
   ├─ activation.json  선택 스킬 정본 매니페스트(선택 스킬을 쓰는 프로젝트에서 기록)
   ├─ cells/<cell>/
   │   ├─ cell.md      이 cell의 현재 상태 요약
   │   └─ phases/{prepare,change}.status.json
   ├─ gates/<group>.status.json   gate의 상태와 검사별 결과. _final은 마지막 전체 검증
   ├─ plans/<cell>/<n>/           verify plan이 만든 항목 단위 계획(plan.json, <arm>.items.json)
   ├─ receipts/<검사 id>/<n>.json 검사를 실행할 때마다 하나. invalidated.json은 무효 표시.
   │                              verify 셀은 <n>.coverage.json(줄 커버리지 sidecar)을 함께 둘 수 있다
   ├─ receipts-index.jsonl        verify 항목 영수증의 결정론 색인(index rebuild로 재생성)
   ├─ logs/            실행기가 받은 검사와 증명 명령의 출력, 작업자의 출력(worker-<n>.log, .exit)
   ├─ journey.jsonl    사건 기록 (추가만)
   ├─ evidence_pointers.json   근거의 위치
   ├─ briefing.md      최신 브리핑 하나 (고쳐 쓴다)
   ├─ monitor.json     종료 훅의 카운터
   ├─ watch.json       감시기의 상태(감시를 켠 캠페인만)
   ├─ watch.jsonl      점검·알림의 원장 (추가만)
   ├─ watch-hooks.json 훅이 마지막으로 불린 시각
   ├─ watch-outbox.json  `watch listen`이 가져갈 메시지
   ├─ watch.lock       점검의 잠금
   └─ .lock            실행기의 잠금
```

| 파일 | 담는 것 | 누가 쓰는가 |
|---|---|---|
| `ACTIVE`, `_sessions.json`, `_resources/*.lease.json`, `_coord/decisions.jsonl` | 다중 활성 인스턴스 목록, 1:1 세션 바인딩·위임·펜싱 원장, 공유 자원 임대·대기 큐, 캠페인 간 조정 결정 | 실행기가 `campaigns/.lock` 아래 원자적으로 쓴다 |
| `campaign.json` | 목표, 연결된 plan·checklist, 대상, 검사, 묶음, 상한, cell 목록 | plan에 따라 손으로 쓴다. 수행 중의 cell 추가·취소·묶음 재편과 cell의 상태는 실행기가 쓴다. 검토 표시·상한·검사 기준은 사용자 승인 없이 바꾸지 않는다 |
| `activation.json` | 이 캠페인에 허용된 선택 스킬 목록과 정본 `SKILL.md` 매니페스트(`mode: "manifest"`) | 선택 스킬 활성화 도구가 쓰고 `pre-tool-hook`과 `status`가 읽는다 |
| `cell.md` | 목표, 확인된 사실, 적용한 변경, 검증, 막다른 길, 남은 계획 | 그 단계의 수행자가 단계를 끝낼 때 현재 상태로 고쳐 쓴다 |
| `phases/*.status.json` | 단계의 상태와 증명 | 실행기가 쓴다. `proof.check`와 `proof.expect`만 미리 손으로 적는다 |
| `gates/`, `plans/`, `receipts/`, `receipts-index.jsonl`, `logs/` | gate의 결과, verify 실행 계획, 검사·항목 영수증과 커버리지 sidecar, 결정론 색인, 원시 출력 | 실행기가 쓴다 |
| `journey.jsonl` | 사건: 단계 전이, 검사, gate, 구조 변경, 검토, 사람에게 넘김, 정체, 세션 인계, 자원 회수 | 실행기가 줄을 추가한다. 기존 줄을 고치지 않는다 |
| `evidence_pointers.json` | 원시 근거와 문서의 경로 | 메인 에이전트가 추가한다 |
| `briefing.md` | 최신 브리핑 | 브리핑 작성자(새 맥락의 서브에이전트) |
| `watch*` | 감시기의 상태, 원장, 전달할 메시지, 훅 흔적 | 실행기가 쓴다 |

아래에서 `pm`은 실행기 `python3 -B <스킬 폴더>/scripts/pm.py`, `lint`는 `python3 -B <스킬 폴더>/scripts/check_campaign.py`다. 실행기는 안내 출력에 이 프로젝트의 실제 경로를 적는다. `ACTIVE`에는 활성 인스턴스 이름을 한 줄에 하나씩 적는다(빈 줄 무시, 중복 제거). `ACTIVE`가 정확히 1줄이면 `--instance`를 생략할 수 있고, 2줄 이상이면 `--instance <camp-id>`(또는 `PM_INSTANCE`)로 대상을 지정한다. 파일이 없으면 활성 캠페인이 없는 것이다.

실행기와 lint는 신뢰 경계가 아니다. 파일의 소유자가 손으로 고쳐 상태를 꾸미는 것을 막지 못한다.

## 다시 시작할 때 읽는 순서

대화 기록을 찾지 않는다. 다음 순서로 읽는다.

1. `pm status`(활성 캠페인이 둘 이상이면 `pm --instance <camp-id> status`, 전체 요약은 `pm status --all` 또는 `pm watch overview`)의 출력: cell·단계·gate의 상태, 세션 바인딩·인계, 공유 자원, 스스로 할 수 있는 일, 사람을 기다리는 결정.
2. 다음에 할 cell의 `cell.md`. "남은 계획"이 다음 행동이고 "막다른 길"은 다시 시도하지 않는다.
3. 더 필요할 때만 `journey.jsonl`의 마지막 몇 줄, `campaigns/_coord/decisions.jsonl`, 근거 포인터가 가리키는 원문.

`cell.md`만 읽고 그 cell을 이어갈 수 없다면 `cell.md`가 모자란 것이다. 고쳐 쓴다.

실행 중인 단계에 선행 조건이 생기면 `status`의 `blocked_by`에서 확인한다. 조건이 충족되면 같은 단계와 시도를 이어간다.

`status`가 활성 캠페인이 없다고 답하면서 일시정지한 캠페인의 이름을 보이면, 그 캠페인은 닫힌 것이 아니라 자리를 비운 것이다. 재개는 사용자가 정한다(아래 「다중 캠페인, 일시정지, 재개, 인계, 종료」).

## 캠페인을 여는 법

1. `_template`을 `campaigns/<camp-id>/`로 복사한다.
2. `campaign.json`의 자리표시(`<<FILL>>`)를 plan대로 채운다: 대상(`target.root`, 필요 시 `target.projects` 또는 `owns`), 검사, 묶음, 마지막 전체 검증의 검사, 상한, cell.
3. `cells/_cell`을 cell마다 `cells/<cell>/`로 복사하고 `cells/_cell`을 지운다.
4. 각 cell의 `cell.md`와 단계 파일을 채운다. 단계 파일에는 `cell`, `proof.check`, `proof.expect`를 미리 적는다.
5. 사용자에게 브리핑 설정 두 가지를 묻는다: 단계가 전환될 때 브리핑을 받을지(기본 받음), 몇 분마다 받을지(기본 없음).
6. `pm --instance <camp-id> open [--briefing-on-phase true|false] [--briefing-every-minutes <분>] [--harness claude|codex|agy --session <id>]`를 부른다. `open`은 대상 저장소 배타성을 검사하고 `ACTIVE`에 `<camp-id>` 줄을 원자적으로 추가하며, `--harness`를 주면 `_sessions.json`에 1:1 바인딩한다.
7. `lint campaigns/<camp-id>`와 `lint --cross`가 모두 통과하는지 확인한다.
8. 감시를 켠다(`SKILL.md`의 「감시 켜기」).

## 채우는 규칙

- **모르는 값을 그럴듯하게 채우지 않는다.** 정해지지 않았으면 그 사실을 사용자에게 올린다. lint의 자리표시 검사에서는 검사 원시 로그(`logs/`)와 위임 작업의 임시 작업물(`cells/<cell>/delegate/<n>/tmp`)을 제외한다.
- **검사는 실패할 수 있어야 한다.** 검사의 `cmd`와 단계의 `proof.check`는 결과를 직접 읽는 명령으로 쓴다. `expect`는 모든 확인이 통과했을 때만 나오는 표식으로 쓴다. 고정 문구를 찍는 명령은 검사가 아니다.
- **단계의 증명은 가볍게 한다.** `proof.check`는 빌드나 정적 확인 같은 자기 확인이다. 묶음의 검사를 여기서 미리 돌리지 않는다.
- **입력은 넓게 선언한다.** 검사의 `inputs`에는 결과를 바꿀 수 있는 경로를 모두 적는다. 빠뜨린 입력은 잘못된 재사용이 된다.
- **상태는 실행기가 쓴다.** 단계의 `state`, `proof.ok`, `proof.source`, `by`, gate 기록, 영수증을 손으로 쓰지 않는다. 실패해도 실행기가 상태 파일을 쓴다. 파일이 없는 것과 실패한 것은 다른 사실이다.
- **근거는 복사하지 않는다.** 원시 로그와 문서는 원래 자리에 두고 `evidence_pointers.json`에 경로만 적는다. 근거 포인터에는 해시를 적지 않는다. 영수증에 있는 Git 객체 ID와 키의 SHA-256은 다시 쓸 입력이 같은지 가르는 값이며 정답의 증명이 아니다.
- **사건은 `journey.jsonl`에만 적는다.** `cell.md`에는 현재 상태만 둔다. 같은 사건을 여러 파일에 되풀이해 적지 않는다.
- **`cell.md`는 짧게 유지한다.** 항목이 비면 "없음"이라고 적는다.

## 파일의 형식

### campaign.json

내용이 JSON이다. `_`로 시작하는 키는 사람을 위한 안내문이다. `schema_version`은 2다.

| 키 | 뜻 |
|---|---|
| `id` | 인스턴스 이름. 폴더 이름과 같게 한다 |
| `goal` | 캠페인의 목표 한 문장 |
| `plan_ref`, `checklist_ref` | 1계층 plan과 checklist의 저장소 상대 경로 |
| `declared` | 선언한 시각 (시간대를 포함한 ISO 8601) |
| `target.root` | 검사가 읽는 대상 Git 저장소. 절대 경로이거나 `campaigns/` 폴더의 부모를 기준으로 한 상대 경로다. 대상 배타성 키는 `git rev-parse --show-toplevel`(비-Git이면 `realpath`)로 정규화한다 |
| `target.projects`, `owns` | 선택. `target.root`가 저장소 루트(`.`)일 때 실제 대상 하위 저장소·비추적 외부 경로 목록을 적으면 각 경로를 배타성 키로 검사한다. 미명시 시 `.` 전체를 소유하므로 `.` 대상 캠페인은 동시에 1개만 허용한다 |
| `target.env_probe` | 실행 환경을 가르는 명령의 목록(예: 컴파일러 버전). 출력이 영수증의 키에 들어간다 |
| `phases` | cell이 밟는 단계. 기본은 `prepare`, `change`다. 검증은 단계가 아니다 |
| `review.round_cap` | 새 맥락 검토의 회차 상한. 기본 3. 3보다 크게 적으려면 plan에 사용자 승인을 남긴다 |
| `budgets` | 상한(아래 표). plan에서 승인받은 값으로 적는다 |
| `briefing` | `on_phase`(단계 전환 브리핑), `every_minutes`(분 단위), `every_hours`(시간 단위). 없으면 `null`. 둘 다 있으면 분이 이긴다. `open`과 `briefing set`이 쓴다 |
| `watch` | 선택. `stall_minutes`(기본 20), `tick_minutes`, `artifacts`(진척으로 볼 경로), `worker`(`harness`, `model`, `effort`, `permission`). 뜻은 progress-monitor 스킬의 `references/watch.md` |
| `decisions` | 선택. `cell_changes`(`ask`이면 cell 추가·취소에 사용자의 답이 필요하다. 없으면 `auto`), `worker_permission`. `policy set`이 쓴다 |
| `checks[]` | 검사의 선언(아래) |
| `groups[]` | 검증 묶음. `group`(이름), `checks`(gate에서 돌릴 검사의 id), 선택 `provides`(이 묶음에서 처음 갖춰지는 환경의 이름 목록. 예: 브랜치 내용, 실제 노드) |
| `final.checks` | 캠페인을 닫기 전에 gate의 결과를 재사용하지 않고 돌릴 검사 |
| `type_enforced` | 선택 불리언(기본 `false`, 신규 `_template`은 `true`). `true`이면 모든 cell에 `type`이 필수다 |
| `cells[]` | `cell`(폴더 이름), `goal`, `group`, 선택 `type`(종류), 선택 `run`(항목 단위 `verify` 계획 등), `needs`(먼저 끝나야 하는 cell), 선택 `requires`(수용에 필요한 환경의 이름 목록), `review`, `origin`, `parent`, `state` |

**환경 배치.** cell이 쓸 수 있는 환경은 자기 묶음과, 구성원의 `needs`를 따라 기다리는 묶음들의 `provides`를 합친 것이다. `requires`에 그 밖의 환경이 있으면 숨은 순환이다(`needs`에는 순환이 없어도 그 환경은 뒤 묶음에서야 생긴다). 실행기는 `open`·`cell add`·`cell move`를 `environment-unavailable`로 거절하고, 이미 실행 중이면 마지막 단계를 막고 `misplaced` 항목으로 보이며 재시도를 지시하지 않는다. 해법은 그 요구를 환경이 처음 생기는 묶음의 cell로 옮기는 것이다. 사람이 정해야 하면 `hitl open --cell <cell> --kind placement`로 넘긴다. `status`는 `requires`를 선언한 cell에 그 목록을, 빠진 환경이 있으면 `missing_environments`도 보인다.

**`checks[]`**

| 키 | 뜻 |
|---|---|
| `id` | 검사의 이름 |
| `cmd`, `cwd` | 명령과 실행 폴더(대상 루트 기준). 종료 코드 0이고 출력에 `expect`가 있으면 통과다 |
| `expect` | 통과했을 때만 출력에 나오는 표식 |
| `inputs` | 이 검사의 결과를 바꿀 수 있는 경로(대상 루트 기준). 대상 저장소가 커밋한 파일이나 폴더여야 한다. glob은 쓰지 않는다. 비었거나 객체 ID를 얻을 수 없으면 매번 실행한다 |
| `env` | 결과를 바꿀 수 있는 환경 변수의 이름 |
| `covers` | 이 검사가 포함하는 더 좁은 검사의 id |
| `timeout_s` | 이 검사의 시간 제한. 없으면 `budgets.check_timeout_s` |

**`budgets`**

| 키 | 기본값 | 뜻 |
|---|---|---|
| `stall_stops` | 2 | 상태 변화 없는 종료 시도가 연속 몇 회면 정체인가 |
| `stall_retries` | 1 | 정체한 일을 다시 시도하는 횟수 |
| `stop_block_cap` | 6 | 상태 변화 없이 종료 훅이 연속으로 막는 상한 |
| `phase_minutes` | 90 | 단계 하나의 시간 예산 |
| `check_timeout_s` | 1800 | 검사 하나의 시간 제한 |
| `exec_retries` | 2 | 같은 입력에서 실행의 실패를 다시 돌리는 횟수 |
| `forced_reruns_per_check`, `forced_reruns_total` | 1, 3 | 강제 재실행의 상한 |
| `auto_cells` | 5 | 수행 중에 스스로 만드는 cell의 상한 |
| `explore_candidates`, `explore_rounds` | 3, 6 | 후보를 실제로 실행하는 방향 조정의 후보 수와 횟수 |

**`cells[]`의 값**

| 키 | 값 |
|---|---|
| `type` | `build`(일반 구현·문서), `verify`(검증), `diagnose`(원인 조사), `measure`(성능·지표 측정). `type_enforced: true`이면 필수 |
| `review` | `none`(검사만으로 닫는다), `user-request`(사용자가 독립 검토를 요청했다), `high-impact`(권한·데이터 손실·외부 변경처럼 영향이 크다), `judgment`(명령 하나로 정답을 가를 수 없다) |
| `origin` | `plan`(캠페인을 열 때 있던 것, 사용자의 답으로 더한 것. 뒤의 것은 `approved_ref`를 둔다), `auto`(수행 중에 스스로 만든 것) |
| `parent` | 이 cell이 갈라져 나온 cell. 없으면 `null` |
| `state` | `open`, `closed`, `cancelled`, `stopped`(사람에게 넘김), `waiting`(사람의 답을 기다림) |

### 단계 상태 파일

`state`는 `pending`, `running`, `done`, `failed` 중 하나다. `attempt`는 시도 번호다. `proof`는 `check`, `expect`, `ok`, `source`를 가진다. `by`는 실행기의 기록 `{"tool": "progress-monitor", "log": "<logs/ 아래 경로>", "executor": "<실행자>"}`다. `by`가 없으면 `done`이 될 수 없다.

### gate 기록

`gates/<group>.status.json`. `_final`은 마지막 전체 검증이고 `members`가 없다.

```json
{"schema_version": 2, "group": "g-alpha", "state": "passed", "runs": 1,
 "started": "...", "ended": "...", "members": ["a-rename", "a-edge"], "hitl": null,
 "checks": [{"check": "alpha-suite", "outcome": "ran", "result": "PASS",
             "receipt": "receipts/alpha-suite/1.json", "via": null},
            {"check": "alpha-unit", "outcome": "covered", "result": null,
             "receipt": null, "via": "receipts/alpha-suite/1.json"}]}
```

- `state`: `pending`, `passed`, `failed`, `waiting`.
- `members`: 통과했을 때의 구성원.
- 실행 중인 기록은 `pid`, `pid_ns`(pid 이름공간), `limit_s`(검사 시간 제한의 합)를 가진다. 끝나면 지운다.
- `outcome`: `ran`(실행함), `forced`(강제로 다시 실행함), `error`(실행이 실패함), `reused`(같은 입력의 통과를 다시 씀), `covered`(넓은 검사의 통과로 덮임), `refused`(거절함). `covered`의 `via`는 덮은 영수증이다.

### 영수증

`receipts/<검사 id>/<n>.json`. 검사를 실제로 실행할 때마다 하나 생긴다.

```json
{"schema_version": 2, "check": "alpha-suite", "n": 1, "scope": "gate",
 "key": {"cmd": "...", "cwd": ".", "expect": "...", "env": {"NAME": "값"},
         "inputs": {"alpha": "<Git 객체 ID>"}, "host": "...", "env_probe": {"<명령>": "<출력>"}},
 "key_sha256": "...", "reusable": true,
 "result": "PASS", "exit_code": 0, "error": null, "log": "logs/alpha-suite-1.log",
 "started": "...", "ended": "...", "seconds": 1.2, "executor": "...",
 "forced": false, "reason": null, "target": "<실행한 작업 트리>", "explore": null,
 "covers": {"alpha-unit": {"inputs": {"alpha": "<Git 객체 ID>"}}}}
```

- 키가 같으면 같은 입력이다. 실행자(`executor`)는 적지만 키에 넣지 않는다.
- `scope`: `gate`, `final`, `explore`. `result`: `PASS`, `FAIL`, `ERROR`(실행의 실패). `error`: `timeout`, `not-found`, `signal`(종료 코드 129~192 포함), `spawn` 또는 `null`.
- `reusable`이 거짓인 영수증(입력이 비었다, 커밋되지 않았다, 대상이 Git 저장소가 아니다, 입력의 Git 객체 ID를 얻을 수 없다, 검사가 도는 동안 입력이 바뀌었다)은 다시 쓰지 않는다.
- `covers`: 이 검사가 덮는 검사마다 실행 직전의 그 검사의 입력. 그 입력이 커밋되지 않았으면 적지 않는다.
- `receipts/<검사 id>/invalidated.json`은 `{"utc": "...", "reason": "..."}`다. 그 시각보다 앞선 그 검사의 영수증과 덮음은 쓰지 않는다.
- **항목 단위 `verify` 영수증과 색인**: `verify close`와 `receipts import`는 `receipts/<cell>/<n>.json`(`kind: "verify-items"`, `scope: "verify"`, `source_commit`, `harness_commit`, `overlay`, `coverage_sidecar`, `items[]`, `extra_items[]`)을 쓰고, 커버리지가 있으면 `receipts/<cell>/<n>.coverage.json` sidecar를 함께 저장한다. 모든 `verify-items` 영수증 항목은 `receipts-index.jsonl`에 한 줄씩 색인되며 `pm index rebuild`로 결정론적으로 재생성하고 `pm history`로 조회한다. 자세한 스키마와 3단 판별 규칙은 progress-monitor 스킬의 `references/verify.md`에 있다.

### journey.jsonl

한 줄이 JSON 객체 하나다. `utc`(시간대를 포함한 ISO 8601)와 `event`가 필수다. 시각은 뒤로 가지 않는다. 실행기가 쓰는 사건은 다음과 같다. ★ 표시한 사건은 lint가 지금의 구성과 맞춰 본다.

| `event` | 필드 |
|---|---|
| `campaign-open` ★ | `cells`(`[{"cell", "group"}]`), `groups`, `briefing`, `briefing_source`(`user` 또는 `default`) |
| `campaign-close` | `reason`(선택) |
| `campaign-pause` | `reason` |
| `campaign-resume` | `reason`, `paused_seconds`(마지막 일시정지부터의 초) |
| `session-handover-request` | `from_harness`, `from_session`, `to_harness`, `to_session`, `ref` |
| `session-yield` | `harness`, `session` |
| `session-handover` | `from_harness`, `from_session`, `to_harness`, `to_session`, `fencing_token`, `ref`, `path`(`dead` 또는 `live`) |
| `resource-reclaimed` | `resource`, `from_campaign`, `from_cell`, `to_campaign`, `to_cell` |
| `phase-start`, `phase-retry` | `cell`, `phase`, `attempt` |
| `phase-close` | `cell`, `phase`, `ok`, `log` |
| `check` | `check`, `outcome`, `scope`, `receipt`, `reason` |
| `gate`, `final` | `group`(gate만), `state`, `checks`, `seconds` |
| `gate-reopen` | `group`, `reason` |
| `cell-add` ★ | `cell`, `group`, `parent`, `review`, `reason`, `type`(있으면), 묶음을 새로 만들었으면 `group_checks`, 사용자의 답으로 더했으면 `ref` |
| `cell-type-set` | `cell`, `from`, `to`, `reason` |
| `type-backfill` | `applied`(`[{"cell", "type"}]`), `review_candidates`(`[<cell>]`) |
| `verify-plan` | `cell`, `n`, `source_commit`, `harness_commit`, `to_run`, `reused_all`, `plan` |
| `verify-close` | `cell`, `n`, `result`, `receipt`, `plan`, `ref`, `counts`, `extra_items` |
| `receipts-import` | `cell`, `n`, `result`, `receipt`, `ref`, `items` |
| `cell-cancel` ★ | `cell`, `reason` |
| `regroup` ★ | `cell`, `from`, `to`, `reason`, 묶음을 새로 만들었으면 `group_checks` |
| `cell-reopen`, `cell-stop` | `cell`, `reason` |
| `cell-resume` | `cell`, `ref` |
| `cell-close` | `cell`. 사람이 받아들여 닫았으면 `accepted_ref`, `round`, `residual`도 둔다 |
| `review-accept` | `cell`, `accepted_ref`, `round`, `residual`(받아들인 차단 지적) |
| `review` | `cell`, `round`, `ran`, `blocking`, `non_blocking`, `clean` |
| `hitl` | `id`, `kind`, `question`, 대상에 따라 `cell`·`group`·`final`·`check`·`cap`·`change` |
| `hitl-answer` | `id`, `ref`, `allow` |
| `invalidate` | `check`, `reason` |
| `explore-open` | `id`, `cell`, `reason` |
| `direction` | `id`(탐색을 했으면), `cell`, `selected`, `ref`, `note` |
| `hang` | `item`, `count`, `directive`(`retry` 또는 `bypass`) |
| `monitor-release` | `blocks` |
| `brief` | `path`(파일 브리핑) 또는 `tick`, `channel`(전달을 확인한 감시 메시지) |
| `briefing-set` | `briefing`, `ref` |
| `policy-set` | `ref`, `cell_changes`·`worker_permission` 가운데 바꾼 것 |
| `approval` | `id`, `kinds`, `cells`, `ref` |
| `approval-revoke` | `id`, `reason` |

그 밖의 사건(원인 판정, 선언의 수정 등)은 실행기의 `event` 명령으로 남긴다.

### 그 밖

- `evidence_pointers.json`의 `pointers[]` 항목은 `kind`, `path`, `cell`, `note`만 가진다. `path`는 저장소 루트 기준 상대 경로이거나 절대 경로다.
- `monitor.json`은 종료 훅의 카운터다: 묶인 세션, 직전 상태의 지문, 변화 없는 시도와 막은 횟수, 항목별 정체 횟수.
- `campaigns/_sessions.json`(`schema_version: 1`)은 1세션 1캠페인 원장이다. `bindings.<camp-id>`에 `campaign`, `harness`(`claude|codex|agy`), `session`, `pid`, `pid_ns`, `pid_start`, `fencing_token`(양의 정수), `bound_utc`, `updated_utc`, `handover`를 두고, `delegates["<harness>:<session>"]`에 1:1 서브에이전트 위임을, `fenced[]`에 이관 후 차단된 구 세션 기록을 둔다.
- `campaigns/_resources/<자원>.lease.json`(`schema_version: 1`)은 공유 자원 임대 원장이다. `resource`, `holder`(`campaign`, `cell`, `harness`, `session`, `pid`, `pid_ns`, `pid_start`, `unit`, `remote_ref`), `acquired_utc`, `heartbeat_utc`, `expires_utc`, `queue[]`(`campaign`, `cell`, `priority`, `requested_utc`)를 둔다.
- `campaigns/_coord/decisions.jsonl`은 캠페인 간 조정 결정의 추가 전용 JSONL 원장이다. 결정 줄(`id`, `utc`, `by`, `campaigns`, `kind`, `text`, `refs`, 선택 `from`·`resource`)과 확인 줄(`type: "ack"`, `id`, `utc`, `by`, `campaign`)을 기록한다.
- `<camp-id>/activation.json`은 선택 스킬 정본 매니페스트다(`mode: "manifest"`, `state`, `requested`, `manifest`). `pre-tool-hook`은 v1.5.0의 `state: "open"` 형식도 하위 호환으로 읽는다.

## 사람의 확인 없이 이어 가기

2계층은 오래 걸리는 작업을 자율적으로 이어 가기 위한 것이다. 자세한 규칙은 progress-monitor 스킬에 있다.

- 단계나 검토 회차마다 사람의 확인을 기다리지 않는다. `decisions.cell_changes`가 `ask`이면 cell의 추가·취소는 사용자가 정한다.
- 한 cell이 멈추면 그 cell과 같은 검증 묶음만 멈춘다. 다른 묶음의 cell을 계속한다.
- 멈춘 cell과 사람을 기다리는 결정은 `journey.jsonl`에 사유와 함께 남고, 브리핑의 맨 위에 모아서 올린다.
- 사용자 승인이 필요한 것은 프로젝트 규칙이 정한 것(최소한 목표·수용 기준·권한의 변경, 외부 발행, 파괴적 변경. `references/contract.md`), 검사 기준과 상한·검토 표시의 변경, 교차 세션·하네스 인계(`session handover --ref`), 살아 있는 공유 자원 임대의 강제 회수(`resource release --force-ref`), 아래의 검토 상한이다.

## 다중 캠페인, 일시정지, 재개, 인계, 종료

서로 다른 대상 저장소를 다루는 캠페인은 `ACTIVE`에 여러 줄로 동시에 열 수 있다. 같은 대상 저장소를 가리키는 캠페인은 `target-already-active`로 거절한다.

- `pm --instance <camp-id> pause --reason <사유>`는 활성 캠페인 하나만 자리를 비운다.
  - 묶음의 gate나 마지막 전체 검증이 다른 프로세스에서 실행 중이면 거절한다. 끝난 뒤에 한다.
  - 감시 작업자를 멈추고 `campaign-pause` 사건을 남기며 `ACTIVE`에서 자기 줄만 지우고 세션 바인딩을 해제한다. 다른 병렬 캠페인은 그대로 둔다.
  - cell·단계·gate·검토·hitl은 그대로 둔다. 실행 중이던 단계도 `running`으로 남는다.
- `pm resume <camp-id> --reason <사유>`는 대상 저장소 배타성을 확인한 뒤 일시정지한 캠페인을 `ACTIVE`에 다시 추가한다.
  - `campaign-resume` 사건을 남기고 종료 훅의 카운터를 비운다. 재개한 세션에서 `session bind` 또는 `watch bind`로 세션을 다시 묶는다.
  - 일시정지한 구간은 단계의 시간 예산에 세지 않는다.
- `pm --instance <camp-id> close [--reason <사유>]`는 캠페인을 닫는다.
  - 마지막 전체 검증이 통과하지 않았으면 `--reason`이 필요하다. 실행 중인 gate가 있으면 거절한다.
  - 감시 작업자를 멈추고 `campaign-close` 사건을 남기며 `ACTIVE`에서 자기 줄만 지우고 세션 바인딩과 위임을 해제한다.
- **교차 세션·하네스 인계**: `pm --instance <camp-id> session handover --harness <새 하네스> --session <새 id> --ref <승인근거>`로만 소유권을 넘긴다. 기존 세션·gate·작업자·대기가 모두 비활성이면 즉시 `fencing_token += 1`로 이관(경로 A)하고, 살아 있으면 `session handover request`로 양보를 요청한 뒤 기존 세션이 `session yield`로 양보를 확정하고 작업이 멈춘 뒤 `session handover complete`로 이관한다(경로 B). 이관 뒤 구 세션은 `session-fenced`로 차단된다.

## 새 맥락 검토

`review`가 `none`이 아닌 cell은 단계를 모두 마친 뒤 새 맥락 검토를 한 번 받는다. 그 검토가 clean이고 묶음의 gate가 통과하면 닫힌다. 검토자는 호스트의 서브에이전트 기능으로 띄우며 대화 이력을 받지 않는다. 수행 중에 생긴 cell은 부모의 표시와 회차를 물려받고, 부모가 없으면 표시가 없다.

**검토자가 읽는 것**

- 그 cell의 폴더와 `campaign.json`.
- 그 cell이 바꾼 파일.
- 그 묶음의 gate 기록과 영수증, 근거 포인터가 가리키는 원문.
- 연결된 1계층 plan과 checklist.
- `journey.jsonl`에서 그 cell의 이전 검토 사건.

**검토자가 내놓는 것**

지적 목록이다. 지적마다 차단인지 비차단인지, 근거의 위치, 다시 확인할 명령을 적는다. 검토자는 파일을 고치지 않는다.

**끝내는 규칙**

검토는 1회가 기본이다. 앞 회차의 차단을 고쳤을 때만 1회씩 더한다. `review.round_cap`(기본 3)은 1회차를 포함한 전체 회차의 최대치이고, 채울 수가 아니다. ★는 실행기가 강제하는 것이다.

- 차단은 완료 기준·보존 계약·권한을 어기거나 결과가 틀린 경우다. 어긴 기준의 위치(plan 절, checklist 항목, 규칙 줄)와 재현(`repro`)을 함께 적은 것만 차단이다. 재현은 명령, 또는 파일:줄과 기대·관측이다. 그 밖은 비차단이다.
- 승인·결정 기록의 지적은 아래 「기록의 판정」대로 뜻으로 가른다. 뜻이 같으면 표현·바이트 차이를 지적하지 않는다. 검토 브리프에 기록을 바이트·줄 단위로 대조하는 일을 넣지 않는다.
- ★ 검토가 "서 있다"는 것은 그 cell이 마지막으로 바뀐 뒤에 기록했다는 뜻이다. 마지막으로 바뀐 때는 모든 단계가 `done`인 상태의 가장 늦은 `ended`다.
  - 단계가 끝나지 않은 cell의 검토는 받지 않는다(`cell-not-settled`).
  - 다른 cell 때문에 gate가 다시 돌아도 서 있는 검토는 그대로다.
- 차단 지적이 없으면 그 회차로 닫는다. 비차단 지적은 기록만 하고 캠페인 안에서 고치지 않는다. 브리핑의 잔여로 올린다.
  - ★ 서 있는 검토가 clean이거나 받아들인 것이면 다음 회차를 받지 않는다(`review-not-needed`).
  - ★ gate가 통과할 때 그 cell은 표시 없는 cell처럼 닫힌다. gate가 이미 통과해 있으면 `cell close`로 닫는다.
- ★ 서 있는 검토에 차단이 있으면 고치기 전에는 다음 회차를 받지 않는다(`fix-first`).
  - 고치려면 `cell reopen`으로 다시 열고, 고친 단계를 마친 뒤 검토를 받는다.
- 2회차부터 검토자는 하나다. 호스트가 정할 수 있으면 추론 강도를 낮게 둔다.
  - 앞 회차 차단 지적의 해소와, 그 수정이 바꾼 줄의 회귀만 본다. 새 결함을 찾으라고 맡기지 않는다.
  - 늦게 발견한 다른 문제는 비차단으로 남겨 브리핑의 잔여로 올린다.
- 1회차의 검토자 수와 도구는 plan이 사유와 함께 정한다. 정하지 않았으면 하나다. 검토자에게는 차단을 먼저, 비차단은 다섯 건까지만 요청한다.
- ★ 회차는 cell마다 센다. 차단 없이 닫힌 cell은 같은 묶음의 다른 cell이 다음 회차로 가도 다시 검토하지 않는다.
- ★ 사람이 남은 차단을 받아들이면 `cell close <cell> --accept-ref <근거>`를 쓴다.
  - 회차를 더하지 않는다. `stopped`인 cell에도 쓴다.
  - 수락은 `review-accept` 사건으로 남는다. 남은 차단은 그 사건의 `residual`에 들어간다.
  - 받아들인 검토는 clean처럼 선다. 다른 cell 때문에 gate가 다시 돌아도 다시 검토하지 않는다.
  - gate가 통과해 있으면 바로 닫힌다. 통과해 있지 않으면 cell이 `open`으로 돌아가고, gate가 통과할 때 닫힌다. 예를 들어 gate가 `pending`인 채 상한에 닿아 멈춘 cell이 그렇다.
- 결론이 난 지적은 다시 열지 않는다. 어떤 지적이 결론 났는지는 메인 에이전트가 `journey.jsonl`의 검토 사건으로 관리하고 검토자에게 알려 준다.
- 검토자가 실행되지 않았으면 통과로 세지 않는다. ★ 그 회차(`ran` false) 뒤에는 다시 검토를 받는다.
- 회차가 `review.round_cap`에 닿았는데 차단 지적이 남거나, 같은 지적과 수정이 새 증거 없이 되풀이되면 그 cell을 멈추고 사람에게 넘긴다. 통과로 치지 않는다.
- 사람에게 넘긴 cell의 대상을 새 cell이나 새 인스턴스로 다시 선언해 회차를 되돌리지 않는다. 다시 열려면 사용자 승인이 필요하다.

**기록의 판정**

승인·결정·질문의 기록은 뜻으로 판정한다. 전사, 인용, 요약, 중계, 답 파일이 모두 여기에 든다. 판정은 검토자와 메인 에이전트가 문장을 읽고 내린다. 바이트·글자·정규식 일치를 기록의 통과 기준으로 쓰지 않는다.

- **통과**: 다음 넷이 원문과 같은 뜻으로 남아 있으면 통과다.
  - 결정: 고른 선택지나 답
  - 대상과 범위: 허용한 것과 허용하지 않은 것
  - 주체: 사용자인지 에이전트인지
  - 시점

  표현, 어순, 띄어쓰기, 문장부호, 줄바꿈, 머리 줄, 인용 꼴, 요약 여부, 뜻을 바꾸지 않는 오타는 결함이 아니다. 원문 전체 대신 원문 위치를 가리키는 포인터로 갈음해도 된다.
- **재검증(차단)**: 뜻이 바뀐 경우만이다.
  - 고른 선택지가 다르다.
  - 허용 범위가 넓어지거나 좁아졌다.
  - 승인하지 않은 것이 승인된 것처럼 적혔다.
  - 에이전트의 판단이나 적용이 사용자의 답으로 적혔다.
  - 결정이 어디에도 남지 않았다.
- 뜻이 같은 기록을 원문 그대로 다시 옮기는 정오 작업을 만들지 않는다. 뜻이 바뀐 곳만 고친다.
- 기계 대조는 바이트가 곧 뜻인 대상에만 쓴다. 코드, 설정, 명령, 그리고 커밋·경로·버전 같은 식별자 값이 그런 대상이다.
- 사용자에게 중계한 질문에 오타가 있어도 뜻이 같으면 다시 묻지 않는다. 뜻이 바뀌었으면 다시 묻는다.

**검토 사건의 기록**

검토 결과는 실행기의 `review record <cell> <review.json>`으로 남긴다. 입력은 `round`, `ran`, `blocking`, `non_blocking`, `clean`이다.

```json
{"round": 1, "ran": true, "blocking": [{"id": "r1-1", "where": "src/parser.rs:88", "repro": "cargo test parse_overflow", "settled": false}], "non_blocking": [], "clean": false}
```

## 검사

```bash
lint                         # 틀을 검사한다
lint campaigns/<camp-id>     # 인스턴스를 검사한다
lint --cross                 # 다중 캠페인 교차 정합(ACTIVE, 배타성, 세션, 자원, 조정)을 검사한다
lint --list-control          # 규칙별 자체검사 결과를 본다
```

검사는 파일을 읽기만 한다. 선언한 검사 명령을 실행하지 않는다. 종료 코드는 통과 0, 규칙 위반 1, 사용법 오류나 해석할 수 없는 입력 2다. `schema_version`이 2가 아닌 선언은 해석할 수 없는 입력이다. 실행할 때마다 자체검사를 먼저 돌린다. 실제 틀로 정상 예제를 만들어 통과를 확인하고, 결함을 하나씩 심은 사본이 그 규칙으로만 실패하는지 본다.

| 규칙 | 실패하는 경우 | 적용 |
|---|---|---|
| `proof-blank` | `proof.check`나 `proof.expect`가 비었다 | 틀, 인스턴스 |
| `source-missing` | `state`가 `done`·`failed`인데 `proof.source`가 비었다 | 틀, 인스턴스 |
| `state-invalid` | `state`가 허용값이 아니다 | 틀, 인스턴스 |
| `done-not-ok` | `state`가 `done`인데 `proof.ok`가 참이 아니다 | 틀, 인스턴스 |
| `undeclared` | 선언에 없는 phase 파일이나 cell 폴더가 있다 | 틀, 인스턴스 |
| `cell-summary-incomplete` | `cell.md`의 여섯 항목 중 없거나 빈 것이 있다 | 틀, 인스턴스 |
| `journey-invalid` | 줄이 JSON 객체가 아니다, `utc`·`event`가 없다, 시각이 뒤로 간다 | 틀, 인스턴스 |
| `pointer-invalid` | 허용 밖의 키가 있다, `kind`·`path`가 없다, 경로가 없다 | 틀, 인스턴스 |
| `declared-missing` | 선언한 cell의 폴더, `cell.md`, phase 파일이 없다 | 틀(뼈대 cell), 인스턴스 |
| `placeholder-left` | 자리표시나 `cells/_cell`이 남았다 | 인스턴스 |
| `no-cells` | cell이 하나도 없다 | 인스턴스 |
| `done-unrecorded` | 단계가 `done`인데 실행기의 기록(`by`)이 없거나 거기 적힌 로그가 없다 | 인스턴스 |
| `closed-without-gate` | cell이 `closed`인데 그 묶음의 gate가 `passed`가 아니거나 gate 기록의 구성원에 없다 | 인스턴스 |
| `structure-unlogged` | `campaign-open`의 구성에 그 뒤의 `cell-add`·`cell-cancel`·`regroup` 사건을 차례로 적용한 것이 지금의 구성과 다르다. `campaign-open` 사건이 없으면 적용하지 않는다 | 인스턴스 |
| `auto-cap-exceeded` | `origin`이 `auto`인 cell이 `budgets.auto_cells`에 사용자가 허용한 수를 더한 것보다 많다 | 인스턴스 |
| `check-duplicate` | 검사의 `id`가 겹치거나, 명령·실행 폴더·환경 변수가 모두 같은 검사가 둘 이상이다 | 인스턴스 |
| `ref-invalid` | cell의 묶음, 묶음과 마지막 검증의 검사, `covers`, `parent`, `needs`가 선언에 없는 것을 가리킨다 | 인스턴스 |
| `gate-not-proven` | gate가 `passed`인데 검사별 결과가 비었거나 통과·재사용·덮임이 아닌 것이 있거나, 가리키는 영수증이 없거나(`verify:<cell>`은 `kind: "verify-items"`·`result: "PASS"` 확인), 선언한 검사나 `run.plan`을 가진 `verify` 셀의 결과가 빠졌다 | 인스턴스 |
| `cell-type-invalid` | `cell.type`이 허용값(`build`·`verify`·`diagnose`·`measure`) 밖이거나, `type_enforced: true`인데 `type`이 빠졌다 | 인스턴스 |
| `cell-type-contradiction` | `cell.type`이 `run` 선언이나 소속 묶음의 `checks`와 모순된다(`verify`에 `run`과 `checks` 둘 다 없음, `measure`에 `run.kind != "measure"` 또는 `run.plan` 있음, `diagnose`에 `run.plan` 있음) | 인스턴스 |

**교차 검사(`lint --cross [--campaigns <폴더>]`).** `ACTIVE` 전체의 대상 배타성, `_sessions.json` 1:1 무결성, `_resources/` 임대 무결성, `_coord/decisions.jsonl` 형식을 읽기 전용으로 검사하고 `summary`에 `CROSS_LINT OK` 또는 `CROSS_LINT FAIL`을 출력한다.

| 교차 규칙 | 실패하는 경우 |
|---|---|
| `active-invalid`, `active-duplicate`, `active-missing`, `active-unreadable` | `ACTIVE` 줄이 올바른 이름이 아니거나 중복됐거나 `campaign.json`이 없거나 읽을 수 없다 |
| `target-overlap` | 두 개 이상의 활성 캠페인이 같은 정규화 대상 저장소 키를 소유한다 |
| `session-invalid`, `session-orphan`, `session-duplicate` | `_sessions.json` 형식이 어긋나거나 없는 캠페인을 가리키거나 같은 `(harness, session)`이 둘 이상의 활성 캠페인에 묶였다 |
| `delegate-invalid` | 위임 항목에 와일드카드·잘못된 키·미바인딩 캠페인·다른 활성 캠페인 충돌이 있다 |
| `resource-invalid` | `_resources/<자원>.lease.json` 형식·보유자·만료 시각·대기 큐가 규약을 어긴다 |
| `coord-invalid` | `_coord/decisions.jsonl` 줄이 JSON 객체가 아니거나 `id`·시간대 포함 `utc`가 빠졌다 |

**검사가 보지 않는 것.** 다음은 규약이며 이 검사가 강제하지 않는다.

- `journey.jsonl`의 기존 줄을 고쳤는지.
- 검사와 증명 명령이 실제로 실패할 수 있는 명령인지, 영수증이 사실인지. lint는 명령을 실행하지 않는다.
- 덮음 선언이 옳은지(넓은 검사가 정말 좁은 검사를 포함하는지).
- 검토 회차가 상한 안인지, 검토 표시가 수행 중에 바뀌었는지.

## 끝낼 때

- 모든 묶음이 통과하거나 멈추거나 취소되면 마지막 전체 검증을 돌리고, 그 결과를 1계층 checklist에 통합 검증으로 적는다. 멈춘 cell과 gate에서 확인되지 않은 검사는 그 상태 그대로 적는다.
- 일시정지한 캠페인은 먼저 재개(`pm resume <camp-id> --reason <사유>`)한 뒤 마지막 전체 검증을 돌리고 끝낸다.
- 감시를 켠 캠페인은 닫기 전에 `pm --instance <camp-id> watch uninstall --apply`로 타이머를 지운다.
- `pm --instance <camp-id> close`로 닫아 `campaign-close`를 남기고 `ACTIVE`에서 자기 줄만 지우며 세션 바인딩을 해제한다(다른 병렬 캠페인의 줄을 보존한다).
- 끝난 인스턴스는 로컬에 남긴다. 인스턴스와 `ACTIVE`, `_sessions.json`, `_resources/`, `_coord/`는 Git이 추적하지 않게 두기를 권한다(`pm init`이 `.gitignore` 예시를 보여 준다). 추적하는 것은 이 문서와 `_template`뿐이다.

## 출처

이 구조는 독립 구현이다. 다음의 방법을 참고했고 코드는 가져오지 않았다.

- 장기 개선 작업에서 쓰던 캠페인 아티팩트 체인: 선언, cell과 phase, 추가만 하는 여정, 근거 포인터.
- Elephant-Goldfish Model(Apache-2.0): 대화 이력 없이 문서만 읽는 검토자와 검토를 끝내는 규칙.
- unlazy(MIT): 결과 하나에 검사 명령·기대값·근거를 두는 원장과, 그 원장을 읽기만 하는 검사.
- "You don't need long context"(arXiv 2611.05306): 짧은 상태 기록과 원본의 선택적 읽기, 단계마다 새 맥락으로 넘기는 인계. `cell.md`의 여섯 항목은 이 논문 부록의 인계 양식을 따랐다.
- 빌드 도구의 결과 재사용(입력이 같으면 다시 실행하지 않는다)과 영향 기반 검사 선택의 일반적인 방법: 영수증의 키와 덮음 선언.
