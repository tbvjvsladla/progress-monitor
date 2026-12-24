# 감시기: 채팅 브리핑과 재개

열린 캠페인에 스스로 할 수 있는 일이 남아 있는데 아무도 진척을 내지 않으면 채팅을 깨우거나 작업자를 띄운다. 감시기의 규칙은 이 문서가 정본이다. 아래 명령은 `python3 -B <스킬 폴더>/scripts/pm.py` 뒤에 붙인다.

- 시계, 판정, 재개, 상한은 실행기가 가진다. 하네스에서 쓰는 것은 메시지 전달, 새 실행자 기동, 훅 호출뿐이다.
- 감시는 `open`한 캠페인에서만 돈다. 감시기는 검사를 돌리지 않고, 캠페인을 열거나 목표·cell을 만들지 않는다. 일시정지하거나 닫은 캠페인에서는 점검을 건너뛴다.
- **하네스의 예약 기능(`/goal`, `/loop`, `/schedule`, 자동화 작업)과 직접 만든 감시 스크립트를 쓰지 않는다.** 예약 기능은 완료와 정지를 모델의 자기 보고로 판단하고 하네스마다 다르게 동작한다. 감시기가 둘이면 쓰는 주체가 둘이 되고, 한쪽은 `watch claim`, 상한, 검증 재사용 규칙을 모른다.

## 켜기

`open` 직후에 한다.

```text
watch bind --harness codex                      # Codex 세션 안에서 부르면 CODEX_THREAD_ID를 쓴다
watch bind --harness claude                     # Claude Code 세션 안에서 부르면 CLAUDE_CODE_SESSION_ID를 쓴다
watch bind --harness agy --session <conversationId>
watch install                                   # 만들 유닛과 작업자 권한을 보인다
watch install --apply                           # systemd 사용자 타이머를 만든다
watch listen                                    # Claude Code·agy만. 백그라운드 명령으로 띄운다
watch doctor
watch overview                                  # 활성 캠페인 전체의 감시·세션·자원 요약
```

- 활성 캠페인이 둘 이상이면 전역 옵션 `--instance <이름>`(또는 `PM_INSTANCE`)을 앞에 붙인다. `watch overview`와 `status --all`은 `ACTIVE`의 모든 캠페인을 한 번에 보여 준다.
- `watch bind`는 `session bind`와 같은 1:1 원장(`campaigns/_sessions.json`)을 갱신한다. 같은 `(harness, session)`이 다른 활성 캠페인에 이미 묶여 있으면 `session-already-bound`로, 이 캠페인이 다른 세션에 이미 묶여 있으면 `campaign-already-bound`로 거절한다. 다른 세션이나 다른 하네스로 이어받으려면 덮어쓰기 대신 `session handover --harness <하네스> --session <id> --ref <근거>`로 명시 이관한다(`watch.json`과 `monitor.json`도 함께 동기화된다).
- `open` 시 `--harness`와 `--session`을 함께 주면 열기와 동시에 `session bind`·`watch bind`가 완료된다.
- 세션 id는 훅이 받는 `session_id`(agy는 `conversationId`)다. 종료 훅이 한 번 불린 뒤에는 `status`의 `monitor`에 보인다. 세션 밖에서 묶을 때는 `--session`에 값을 적는다. 명령에 변수를 그대로 넣으면 권한 확인이 뜬다.
- `watch bind`를 하지 않고 타이머만 깔면 작업자의 하네스를 알 수 없다. `campaign.json`의 `watch.worker.harness`를 적거나 먼저 묶는다.
- systemd가 없으면 `watch install`은 crontab 한 줄만 보인다. 그때는 백그라운드 작업자가 뜨지 않는다.
- 브리핑 주기는 `open --briefing-every-minutes <분>`으로 정하고, 연 뒤에는 `briefing set --every-minutes <분> --ref <근거>`로 바꾼다. 분 값이 있으면 `every_hours`보다 우선한다. `briefing set --on-phase true|false --ref <근거>`는 단계 전환 브리핑을 바꾼다.
- 점검 간격은 브리핑 주기와 5분 가운데 작은 값이다(`watch.tick_minutes`로 정할 수 있다). 간격이 달라지는 변경을 했으면 `watch install --apply`를 다시 부른다.

`campaign.json`의 `watch` 키:

| 키 | 기본값 | 뜻 |
|---|---|---|
| `stall_minutes` | 20 | 산출물이 없으면 정체로 보는 시간 |
| `tick_minutes` | 위 참조 | 점검 간격 |
| `artifacts` | 없음 | 진척으로 볼 산출물의 경로 목록. `campaigns/` 폴더의 부모 기준 |
| `worker` | 없음 | 작업자의 `harness`, `model`, `effort`, `permission`. 없으면 묶은 세션의 하네스와 그 하네스의 설정을 쓴다 |

## 상태

`status`의 `watch`에 상태, 사유, 마지막·다음 점검, 진척 시각, 작업자, 재개 단계, 마지막 전달, 경고가 있다. 상태는 파일과 프로세스에서 낸다. 에이전트의 문장, 로그가 늘어난 것, 프로세스가 살아 있는 것만으로는 진척이 아니다.

- **강한 진척**: `done`이 된 단계, 실제로 실행해 `PASS`나 `FAIL`을 낸 영수증, 기록한 검토, 대상 저장소의 새 커밋.
- **약한 진척**: 대상 저장소의 커밋 안 된 변경, cell 폴더의 산출물, `watch.artifacts` 경로의 변경(크기·수정 시각). `cell.md`, `journey.jsonl`, `monitor.json`, `briefing.md`, `watch*`, `logs/`, 단계 파일은 세지 않는다.

위에서부터 처음 맞는 줄이다.

| 상태 | 근거 |
|---|---|
| `user-stopped` | `watch pause`, 또는 열려 있는 채팅의 마지막 턴이 중단됐고 그 뒤 사용자의 입력이 없다 |
| `executor-down` | 작업자가 실행자 측 실패로 끝났고 다시 시도할 때가 아직 아니다 |
| `waiting-live` | 등록한 대기의 대상이 기한 전에 살아 있거나, gate·마지막 검증이 검사 시간 제한 안에서 돈다 |
| `waiting-human` | 할 일과 작업자가 없고 답을 기다리는 결정이 있다 |
| `complete` | 할 일, 작업자, 결정이 없다 |
| `resumed` | 재개 요청 **뒤에** 새 산출물이 생겼다 |
| `resume-requested` | 채팅을 깨웠거나 작업자를 띄웠고 산출물이 아직 없다 |
| `turn-silent` | 채팅의 턴이 열린 채 `stall_minutes` 동안 세션 기록이 늘지 않았다 |
| `stalled` | 할 일이 있는데 (가) 턴, 서브에이전트, 작업자, 대기가 없는 상태가 점검 한 주기 이어졌다, (나) `stall_minutes` 동안 산출물이 없다, (다) `phase_minutes` 동안 강한 진척이 없다. 셋 중 하나 |
| `progressing` | `stall_minutes` 안에 산출물이 바뀌었다 |
| `unproven` | 아직 확인한 산출물이 없다 |

## 메시지

점검 번호가 든 `[progress-monitor 점검 #<번호>]` 메시지를 만든다. 브리핑 때(주기, 또는 단계·gate 전환)나 재개할 때 보낸다. 내용은 승인한 계획, 상태와 사유, 마지막 진척, 직전 브리핑 뒤의 변화, 기다리는 결정, 다음 일이다.

받은 쪽이 할 일:

1. 변화가 없어도 채팅에 브리핑을 남긴다. 상태 값을 바꿔 쓰지 않는다.
2. **재개 지시**(`watch claim`을 부르라는 메시지)면 먼저 `watch claim <번호>`를 부른다. 성공했을 때만 일하고, 한 항목에서 끝내지 않고 `status`의 `actionable`이 비거나 사람의 결정만 남을 때까지 이어 간다. 거절되면 고치지 않는다.
3. 긴 턴 도중에 훅으로 들어온 메시지면 브리핑하고 하던 일을 계속한다.
4. 그 밖의 메시지는 현황만 보고한다. 그 메시지로 일을 시작하지 않는다.
5. Claude Code·agy는 **먼저** `watch listen`을 백그라운드 명령으로 다시 띄운다. 메시지의 둘째 줄이 이 지시다. 살아 있는 listen 없이 `watch claim`을 부르면 응답의 `listen`이 다시 알리고, `status`의 `watch.warnings`에도 남는다.

전달은 세션 기록에 그 메시지와 뒤따른 에이전트 답이 있을 때만 확인한 것으로 보고 `brief` 사건을 남긴다. 앞 메시지가 전달되기 전에는 queue에 새로 쌓지 않는다. 묶은 세션의 창이 닫혀 있으면 메시지를 보내지 않는다.

| 하네스 | 쉬는 채팅 | 턴이 도는 채팅 | 전달 확인 |
|---|---|---|---|
| Codex | `codex queue` | 도구 사용 후 훅 | 세션 기록 |
| Claude Code | `watch listen`(백그라운드 명령) | 도구 사용 후 훅 | 세션 기록 |
| Antigravity CLI(agy) | `watch listen`(백그라운드 명령) | 없음 | 확인할 수 없다 |

`watch listen`은 메시지가 생기면 출력하고 끝난다. 하네스가 그 결과를 새 턴으로 전달한다. 캠페인이 일시정지·종료됐거나 `--timeout-s`가 지나면 `message` 없이 끝난다. 살아 있는 `watch listen`이 없으면 그 채팅에는 통로가 없으므로, 정체하면 작업자를 띄운다. listen이 가져간 메시지는 `handed`다. 전달 확인은 아니며, 다음 브리핑 때가 되면 새 메시지를 보낸다. 앞 메시지에 늦게 답해도 그 전달은 기록한다.

## 긴 대기

긴 대기는 `sleep`으로 하지 않는다. 작업을 백그라운드로 띄우고 대기를 등록한 뒤 턴을 끝낸다. 기한은 시간대를 포함한 ISO 8601이며 필수다.

```text
watch wait --until <기한> --pid <번호> --reason <사유> --cell <cell>
watch wait --until <기한> --unit <systemd 사용자 유닛> --reason <사유>
```

대상이 살아 있지 않거나 기한이 지났으면 거절한다. 샌드박스 안에서 `--pid`로 등록한 대기는 점검이 `/proc`에서 그 프로세스를 찾지 못하면 끝난 것으로 본다. 대기 중에는 `waiting-live`이며 종료 훅도 막지 않는다. 대기가 끝나거나 기한이 지나면 다시 판정한다.

## 재개 사다리

정체한 항목마다 센다.

1. **채팅.** 통로가 있으면 묶은 채팅에 재개 지시를 보낸다.
2. **작업자.** 채팅이 안 되면 새 맥락의 백그라운드 작업자를 하나 띄운다(`codex exec`, `claude -p`, `agy -p`를 systemd 사용자 유닛으로). 직전 시도가 있으면 그 출력의 끝을 주고 같은 방법을 되풀이하지 말라고 한다. 작업자는 항목 하나만 맡는다.
3. **사람.** 상한에 닿으면 그 항목에 `hang` 결정을 열고 알린다. 다른 항목은 계속한다. `hitl answer`로 답하면 그 항목을 처음부터 센다.

| 상한 | 값 |
|---|---|
| 산출물 없이 끝난 작업자(항목당 연속) | 2 → 사람 |
| 강한 진척 없이 끝난 작업자(항목당) | 3 → 사람 |
| 강한 진척 없이 끝난 채팅 재개(항목당) | 3 → 작업자 |
| 채팅이 연달아 성과 없이 끝난 서로 다른 항목 | 2 → 뒤 항목은 바로 작업자 |
| 대기를 등록하고 끝낸 턴을 성과 없음에서 빼 주는 횟수(항목당) | 3 |
| 작업자의 실행 시간 | `phase_minutes`(대기 중에는 멈춘다) |
| 작업자의 무출력 | `stall_minutes`(대기 중에는 멈춘다) |
| `watch claim`을 받는 시간 | 브리핑 주기와 `stall_minutes` 가운데 큰 값 |

- 전달한 재개 지시가 산출물 없이 끝났거나, 창이 닫혔거나 중단됐거나, 브리핑 주기(없으면 `stall_minutes`) 동안 답이 없으면 그 항목은 작업자에게 간다.
- 그 항목의 시도가 강한 진척을 내면 그 항목의 셈을 지운다. 채팅이나 사람이 산출물을 내면 채팅부터 다시 깨운다.
- 채팅의 턴은 끊지 않는다. 턴이 돌면서 `stall_minutes` 동안 산출물이 없으면 도구 사용 후 훅으로 방법을 바꾸라고 한 번 알리고, 다시 `stall_minutes`가 지나면 사람에게 알린다. `turn-silent`도 알림만 보낸다.

## 다중 캠페인 관측

`campaigns/ACTIVE`에 여러 캠페인이 동시에 열려 있을 때 각 캠페인의 감시기·타이머·훅은 서로 격리돼 동작한다.

- `watch overview`: `ACTIVE`의 모든 캠페인을 인스턴스별로 구분해 상태, 대상 저장소(`canonical_targets`), `session_binding`, `handover`, 공유 자원 보유·대기(`resources`), 허용 선택 스킬(`selected_skills`), `actionable_count`, `watch`, 미확인 조정 기록(`unacked_coord`)을 한 번에 출력한다.
- `status --all`: 활성 캠페인 전체의 상세 `status`와 세션·공유 자원·미확인 조정 기록을 한 번에 출력한다.
- `watch tick --instance <이름>`은 `ACTIVE` 목록에 `<이름>`이 들어 있는지 확인해 비활성·일시정지·닫힌 캠페인은 건너뛴다. 다른 활성 캠페인에는 간섭하지 않는다.
- `post-tool-hook`과 `stop-hook`은 `campaigns/_sessions.json`으로 현재 세션에 바인딩된 캠페인 1개만 라우팅한다. 인계 요청(`handover-request`)이 걸린 구 세션에는 다음 일 대신 즉시 중단·양보(`session yield`) 지시를 전달한다(Codex는 `queue`, Claude Code·agy는 `watch-outbox.json` 및 훅 응답).

## 쓰는 주체는 하나

- 채팅과 작업자는 캠페인의 쓰기 권한 하나를 나눠 쓴다. 채팅의 턴이 도는 중이거나, 채팅이 띄운 서브에이전트가 돌거나, `watch claim`이 유지되는 동안에는 작업자를 띄우지 않는다. 채팅의 권한은 턴과 서브에이전트가 모두 끝나거나 세션 프로세스가 없어지면 풀린다. 턴 상태를 읽을 수 없는 agy는 claim 뒤 `stall_minutes` 동안 산출물이 없으면 풀린다.
- 캠페인의 소유권을 다른 세션·하네스로 넘길 때는 `session handover`를 사용한다. 기존 세션·gate·작업자·대기가 모두 비활성일 때만 즉시 이관(경로 A)하고, 살아 있으면 `session handover request`로 양보를 요청한 뒤 기존 세션의 `session yield`와 작업 정지를 확인하고 `session handover complete`로 `fencing_token`을 올려 이관한다(경로 B). 이관 뒤 구 세션은 `session-fenced`로 차단된다.
- `watch claim`은 `watch pause`, 사용자 중단, 작업자 실행 중, 지난 점검 번호면 거절한다.
- 작업자가 도는 동안의 브리핑은 현황만 전하고, 종료 훅은 다음 일을 지시하지 않는다. 사용자가 직접 입력한 지시는 막지 않는다.
- 작업자는 `PM_WORKER=1`과 `PM_INSTANCE=<인스턴스>`로 뜨며 훅이 그 세션을 묶지 않는다. `pre-tool-hook`은 `PM_WORKER=1`과 `PM_INSTANCE`로 그 캠페인의 허용 선택 스킬만 적용한다. 작업자는 `phase close --attempt <번호>`로 자기 시도임을 확인한다.

## 채팅의 서브에이전트

채팅의 턴이 끝났어도 그 채팅이 띄운 서브에이전트가 돌면 채팅이 일하는 중이다. "아무도 일하지 않는다" 판정과 작업자 기동이 없고, claim이 유지되며, 그 재개 지시는 실패나 성과 없음으로 세지 않는다. 종료 훅도 다음 일을 지시하지 않는다. 브리핑은 queue나 listen으로 간다.

| 하네스 | 도는 서브에이전트 |
|---|---|
| Claude Code | 세션 기록에 백그라운드 시작(`async_launched`)이 있고 그 `<task-notification>`의 종료 상태가 아직 없다. 알림 뒤에 그 에이전트의 기록이 더 늘면 다시 도는 것으로 본다 |
| Codex | 이 세션에서 갈라진 rollout(`parent_thread_id`)의 턴이 열려 있다. 창이 열어 둔 rollout에서 찾고, 창을 볼 수 없으면 묶은 날부터의 날짜 폴더에서 찾는다 |
| agy | 알 수 없다 |

- 기록이 `stall_minutes` 동안 늘지 않은 서브에이전트는 세지 않는다. 다만 **마지막 도구 호출에 결과가 없으면**(권한 확인 대기 등) 마지막 기록에서 `phase_minutes`(기본 90분)까지 세고, `stall_minutes`가 지나면 사람에게 한 번 알린다. 그동안 작업자는 띄우지 않는다. 창이 닫혔거나 종료 알림이 오면 세지 않고, 지금 창의 프로세스가 시작하기 전에 마지막으로 쓰인 기록(닫힌 이전 창의 것)도 세지 않는다. 창이 살아 있는지 알 수 없어도 같은 상한까지만 센다.
- 점검이 아직 보지 못한 기록의 나이는 파일의 수정 시각으로 잰다. 감시기가 멈춰 있어도 종료 훅은 조용해진 서브에이전트를 세지 않는다.
- 산출물 없이 기록만 늘면 살아 있는 채팅과 같이 방법을 바꾸라는 지시를 한 번 queue나 listen으로 보내고, `stall_minutes`가 더 지나면 사람에게 알린다. 산출물의 `stall_minutes`·`phase_minutes` 기준은 그대로다.
- 서브에이전트 안에서 불린 훅(`agent_id`, 또는 Codex의 하위 rollout)은 채팅의 호출로 보지 않는다. 세션을 다시 묶지 않고, 브리핑을 받지 않고, 훅 흔적으로 남지 않는다.

## 실행자 측 실패

작업자의 마지막 오류 이벤트로 가른다. 산출물 없음으로 세지 않고, 모델이나 하네스를 바꾸지 않는다.

| 종류 | 처리 |
|---|---|
| 사용 한도, 용량, 연결 | 10, 20, 40, 이후 60분 간격으로 다시 시도. 처음 한 번 알린다 |
| 인증, 설정(작업자의 하네스나 권한 설정이 잘못됨) | 다시 시도하지 않고 알린다. 원인을 고친 뒤 `watch resume --reason <사유>` |

Codex와 Claude Code의 오류만 가른다. agy의 실패와 구분할 수 없는 실패는 산출물 없음으로 센다.

## 권한

- 작업자의 권한을 정하지 않으면 실행기는 권한 옵션을 붙이지 않는다. 그 프로젝트에서 새로 연 세션처럼 하네스의 설정을 따른다.
- Codex는 프로젝트의 `.codex/config.toml`과 사용자 설정을 따른다. 전체 권한으로 설정된 프로젝트면 작업자도 전체 권한이다. 권한 설정이 없으면 작업 폴더에만 쓸 수 있고 네트워크는 막히므로, 실행기가 캠페인 폴더, 대상 저장소, 그 `.git`을 쓰기 경로로 더한다. Codex가 신뢰하지 않은 프로젝트에서는 설정이 무시되고 읽기 전용이 된다.
- Claude Code 작업자는 하네스 기본 권한이면 파일을 쓰지 못할 수 있다. agy는 실행기가 권한을 정하지 못하므로 agy의 설정에서 쓰기를 허용한다. `watch install`이 경고를 보인다.
- **`policy set --worker-permission <값> --ref <근거>`는 사용자가 직접 정했을 때만 부른다.** `--ref`에는 그 결정이 기록된 곳을 적는다. 이 값은 하네스의 설정보다 먼저다. 실행기는 이 기록이 있어야만 `danger-full-access`와 `bypassPermissions`를 옵션으로 붙인다.

## 결정과 사전승인

`running`, "진행 중", "BLOCKED"라고 말하거나 적는 것은 아무것도 바꾸지 않는다. 상태는 `status`만이다. 막힌 항목은 `hitl open --cell <cell> --kind <종류> --question <물음>`으로 넘기고 다른 일을 한다.

사용자가 미리 허락한 결정은 `approval add`로 기록한다.

```text
approval add --kinds attempt-budget,approach --cell <cell> --ref <근거>
approval revoke <id> --reason <사유>
```

- 종류는 닫힌 목록이다: `attempt-budget`(시험·재시도 횟수), `forced-rerun`, `cell-resume`, `approach`(범위 안의 방법 선택).
- 그 종류와 대상 cell로 `hitl open --cell`을 부르면 `already_approved`와 근거가 온다. 그때는 cell이 기다리지 않는다.
- `hang`, 그 밖의 종류, 실행기가 스스로 여는 상한 결정(`forced-rerun-cap`, `exec-retry-cap`, `auto-cell-cap`)은 언제나 사람에게 간다.

## cell 추가·취소

`decisions.cell_changes`가 `ask`이면(새 `_template`의 값) `cell add`와 `cell cancel`에 사용자의 답이 필요하다. 값이 없는 캠페인은 `auto`다.

1. `--ref` 없이 부르면 `cell-change-needs-user`로 거절하고 결정(`cell-change`)을 연다. 사용자에게 묻고 다른 일을 계속한다.
2. 승낙이면 `hitl answer <id> --ref <근거> --allow` 뒤에 같은 명령을 `--ref <근거>`와 함께 다시 부른다.
3. 거절이면 `--allow` 없이 `hitl answer`를 부른다. 그 변경은 `cell-change-denied`로 남는다. 거절 뒤에 `--ref`를 주어 다시 부르면 새 `cell-change` 질문이 열린다. 사용자가 그 질문에 허락하면(`hitl answer <id> --ref <근거> --allow`) **그 `--ref`로만** 된다(앞뒤 공백은 빼고 비교).

더하고 뺀 `--ref`는 `journey.jsonl`의 `cell-add`, `cell-cancel` 사건에 남는다.

사용자가 승인해 더한 cell은 `auto_cells`에 세지 않는다. 방식은 사용자의 결정으로 `policy set --cell-changes ask|auto --ref <근거>`로 바꾼다.

## 알림

사람에게 알리는 때: 항목을 넘겼을 때, 실행자를 쓸 수 없을 때, `turn-silent`·`user-stopped`, 작업자를 멈추지 못했을 때, 종료 훅이 세션을 놓았을 때(감시기가 이어받는 경우는 제외), 점검 유닛이 실패했을 때. WSL은 Windows 알림, 그 밖은 `notify-send`를 쓴다.

## `watch doctor`가 확인하는 것

남은 흔적으로 판정한다. 하나라도 `unproven`이면 종료 코드 1이다.

| 항목 | `ok`의 조건 |
|---|---|
| `stop_hook`, `post_tool_hook` | 훅 파일에 항목이 있고, 묶은 세션에서 묶은 뒤 최근 24시간 안에 불렸다(agy는 `stop_hook`만) |
| `timer` | 유닛 파일이 있고 타이머가 돈다 |
| `last_tick` | 마지막 점검이 점검 간격의 2배 이내다 |
| `session` | 묶은 세션의 기록 파일이 있다 |
| `delivery` | 지금 묶은 세션에 메시지가 전달됐다 |

- 켠 직후에는 `unproven`이 정상이다. 첫 점검과 첫 브리핑 뒤에 다시 부른다. 그래도 남는 항목은 사용자에게 알린다.
- agy는 `delivery`를 확인할 수 없어 늘 `unproven`이 남는다.
- 작업자를 띄울 수 있는지, 권한이 충분한지, 알림이 보이는지는 확인하지 않는다.

## 멈추기

| 하려는 일 | 명령 |
|---|---|
| 자동 재개만 멈춘다. 브리핑은 현황만 전한다 | `watch pause --reason <사유>`, 다시 켜기 `watch resume --reason <사유>` |
| 캠페인을 비운다. 작업자 유닛도 멈추고 `ACTIVE`에서 자기 줄만 지운다 | `pause --reason <사유>` |
| 캠페인을 닫는다. 작업자를 멈추고 `ACTIVE`에서 자기 줄을 지우며 세션 바인딩을 해제한다 | `close [--reason <사유>]` |
| 타이머를 지운다 | `watch uninstall --apply` |

`watch pause`와 `watch uninstall`은 이미 도는 작업자를 멈추지 않는다. 캠페인을 닫을 때는 `close`를 부르기 **전에** `watch uninstall --apply`로 타이머를 지운다. `pause`와 `close`는 `ACTIVE`에서 해당 캠페인 줄만 제거하므로 다른 병렬 캠페인에는 영향을 주지 않는다.

## 직접 만든 감시기에서 바꾸기

직접 만든 타이머나 스크립트가 있으면 두 감시기를 함께 돌리지 않는다. 사용자에게 알리고 이전 것을 먼저 끈다. 그다음 `briefing set`, `watch bind`, `watch install --apply`, `watch doctor` 순서로 켠다. 이미 연 캠페인의 cell 변경 방식을 `ask`로 바꿀지는 사용자가 정한다.

## 한계

- 컴퓨터나 WSL이 꺼지면 아무것도 돌지 않는다. 켜진 뒤의 첫 점검이 빈 구간을 적는다.
- 감시기는 `/proc`와 systemd 사용자 유닛을 쓴다. Linux가 아닌 곳은 지원하지 않는다.
- agy는 턴 상태와 서브에이전트를 알 수 없다. 전달 확인, `turn-silent`, "아무도 일하지 않는다" 판정이 없다. `watch claim`의 권한은 창이 열려 있어도 `stall_minutes`(기본 20분) 동안 산출물이 없으면 풀린다. 그보다 오래 산출물 없이 일하는 중이었다면 작업자와 겹쳐 쓰는 주체가 둘이 될 수 있다. 그런 일은 `stall_minutes`를 늘리거나 `watch wait`로 등록한다.
- 창의 시작 시각은 처음 본 때 한 번 계산한다. 창을 연 뒤 첫 훅이나 `watch bind` 전에 컴퓨터가 절전에 들어갔다 깨어나면 시각이 늦게 잡혀, 그 전에 띄운 서브에이전트를 못 볼 수 있다.
- 살아 있는 서브에이전트가 권한 확인이나 출력 없는 명령으로 `phase_minutes`보다 오래 멈춰 있으면 작업자가 뜬다. 그 뒤에 권한을 승인하면 쓰는 주체가 둘이 될 수 있으니, 승인하기 전에 `status`로 작업자가 도는지 본다. 긴 명령은 `watch wait`로 등록한다.
- 서브에이전트 판정은 하네스의 기록 형식에 기댄다. 형식이 바뀌면 서브에이전트를 못 볼 수 있다.
- Codex는 검토하지 않은 훅을 알림 없이 건너뛴다([hooks.md](hooks.md)). 타이머 경로는 훅 없이도 돈다.
- 실제 시험은 아주 작은 cell로 했다. Codex는 queue와 훅, Claude Code와 agy는 `watch listen`으로 쉬는 채팅에 메시지가 들어가는 것을 확인했다. 몇 시간짜리 캠페인의 동작은 확인하지 않았다.
