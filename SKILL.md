---
name: progress-monitor
description: "2계층 캠페인을 수행할 때 쓴다. 검증을 묶음의 gate에서만 한 번 돌리고(재사용·덮임·재실행 거절), 단계를 새 맥락의 수행자에게 넘기며, 정체를 알아채 우회하고 감시기로 브리핑·재개하며, 수행 중의 방향 조정과 사람에게 넘김을 기록한다. 캠페인이 없는 과업에는 쓰지 않는다."
metadata:
  runtime: "Rust(cargo, 설치 때 빌드), Git"
  version: "2.6.0"
---

# 진행 감시 (progress-monitor)

승인된 Long E2E 과업을 cell로 나눠 **끊기지 않게**, 고른 품질로 수행하고, cell의 종류로 **중복·반복 검증을 줄여** 시간을 아끼는 운영 규칙과 실행기다. 감시기는 그 수단이다. 캠페인을 열 때부터 닫을 때까지 이 스킬을 따른다.

- 파일의 구조와 형식의 정본은 `campaigns/README.md`다. 이 스킬은 **언제 무엇을 하는가**의 정본이다.
- 목표, 범위, 검사와 기준, 검토 표시, 상한은 과업의 plan이 정한다. 이 스킬은 그것을 바꾸지 않는다.
- 실행기는 수용을 판정하지 않는다. 수용은 과업의 checklist와 사용자가 한다.
- 승인·문서·권한은 이 프로젝트의 규칙을 따른다. 캠페인이 그 규칙에 기대하는 최소 계약은 [contract.md](references/contract.md)다. 프로젝트 규칙이 더 엄격하면 그쪽을 따른다.
- `campaigns/`가 없으면 먼저 `init`으로 깐다(아래 "설치").

## 지킬 것

1. **검증은 gate에서만 한다.** cell은 `prepare`와 `change`만 밟는다. 묶음의 검사는 구성원의 `change`가 모두 끝난 뒤 `gate run`으로 한 번 돌린다. 단계 안에서 묶음의 검사를 미리 돌리지 않는다.
2. **상태는 실행기가 쓴다.** 단계의 `done`, gate의 결과, 영수증, 사건을 손으로 쓰지 않는다. 실행기의 기록이 없는 `done`은 lint가 잡는다.
3. **통과한 검사를 다시 돌리지 않는다.** 같은 입력으로 통과한 검사는 재사용하고, 넓은 검사가 통과하면 좁은 검사는 덮임으로 닫는다. 같은 입력으로 실패한 검사는 다시 돌리지 않는다. 입력을 고친다.
4. **건너뛴 것은 통과가 아니다.** 재사용과 덮임은 근거가 된 영수증을 가리킨다. 실행하지 않은 검사를 통과했다고 적지 않는다.
5. **단계 하나는 새 맥락의 수행자 하나가 맡는다.** 메인은 주소(캠페인 폴더, cell, 단계)만 넘기고 몇 줄의 결과만 받는다. 수행자의 작업 내용을 메인의 맥락으로 옮겨 적지 않는다.
6. **멈추지 않는다.** 할 일이 없어지거나 사람의 결정만 남을 때까지 항목을 차례로 이어 간다. 막힌 항목은 그 cell에 `hitl open --cell`로 넘기고 다른 일을 계속한다. 한 cell이 멈추면 그 cell과 같은 검증 묶음만 멈춘다.
7. **정체는 한 번 다시 시도하고 우회한다.** 같은 일을 세 번 붙들지 않는다.
   - 단, 그 묶음 시점에 없는 환경(브랜치 내용, 실제 노드 등)이 막은 일은 다시 시도하지 않는다. 다시 해도 환경은 생기지 않는다. cell의 `requires`를 묶음의 `provides`에 맞춰 선언하면 실행기가 `open`·`cell add`·`cell move`에서 거절하고, 실행 중에 드러나면 `misplaced` 항목으로 보이고 종료 훅은 곧바로 사람에게 넘기라고 지시한다. 선언 전에 드러났으면 같은 단계를 재시도하지 말고 `hitl open --kind placement`로 배치를 넘긴다.
8. **방향 조정은 스스로 하고 기록한다.** cell의 추가·취소·묶음 재편은 실행기 명령으로 한다. `decisions.cell_changes`가 `ask`면 추가·취소는 사용자의 답이 필요하다. 목표·수용 기준·범위·검사 기준·상한·검토 표시·권한을 바꾸는 일은 사람에게 넘긴다.
9. **사람을 기다리는 동안 다른 일을 한다.** 넘긴 결정은 시한 없이 기다린다. 시간이 지났다는 이유로 스스로 정하지 않는다.
10. **마지막에 전체 검증을 한 번 돌린다.** 묶음 사이의 상호작용은 여기서 잡는다.
11. **상태는 `status`만이다.** `running`, "진행 중", "BLOCKED"라고 말하거나 적은 것은 상태가 아니다.
12. **긴 대기는 `watch wait`로 등록하고 턴을 끝낸다.** `sleep`으로 기다리지 않는다.
13. **재개 메시지를 받으면 먼저 `watch claim <번호>`를 부른다.** 거절되면 고치지 않는다.
14. **하네스의 예약 기능(`/goal`, `/loop`, `/schedule`, 자동화 작업)과 직접 만든 감시 스크립트를 쓰지 않는다.** 완료와 정지가 모델의 자기 보고가 되고, 감시기가 둘이면 쓰는 주체가 둘이 된다.
15. **1세션 1캠페인과 대상 저장소 배타성을 지킨다.** `campaigns/ACTIVE`는 여러 줄로 서로 다른 대상 저장소의 캠페인을 동시에 담는다. 같은 대상 저장소는 동시에 열 수 없다(`target-already-active`). 한 세션은 활성 캠페인 하나에만 바인딩하고, 다른 세션·하네스로 넘길 때는 자동 덮어쓰기를 금지하며 `session handover --ref`로 명시 이관한다.
16. **공유 자원은 임대와 조율로 나눈다.** 여러 캠페인이 함께 쓰는 워커 에이전트·공용 도구는 `resource lease`로 임대하고, 충돌·양보는 `resource yield`·`coord add`로 남긴다. TTL이 만료돼도 보유자의 프로세스·유닛·원격 작업이 살아 있으면 자동 회수하지 않는다.

## 감시 켜기

`open` 직후에 한다. 상태, 상한, 권한, 끄는 법은 [watch.md](references/watch.md)가 정본이다.

1. 브리핑 주기(분)는 `open --briefing-every-minutes <분>`으로 준다. `open --harness claude|codex|agy --session <id>`를 함께 주면 연 직후 세션도 1:1로 묶는다.
2. `watch bind --harness codex|claude|agy`로 브리핑을 받을 채팅을 묶는다. agy는 `--session <conversationId>`도 준다(Claude Code는 세션 안에서 부르면 환경 변수를 쓴다). `watch bind`는 `session bind`와 같은 1:1 원장(`campaigns/_sessions.json`)을 쓰므로 다른 세션에 이미 묶인 캠페인은 덮어쓰지 않고 거절한다.
3. `watch install`로 만들 것을 보고 `watch install --apply`로 타이머를 만든다. 타이머는 `watch tick`을 불러 점검한다.
4. Claude Code·agy는 `watch listen`을 백그라운드 명령으로 띄운다.
5. `watch doctor`를 부른다. 첫 브리핑 뒤에 다시 부르고, `unproven`으로 남는 항목은 사용자에게 알린다. 여러 활성 캠페인을 한 번에 보려면 `watch overview`를 부른다.

## 흐름

1. **연다.** 인스턴스를 만든다(`campaigns/README.md`). 사용자에게 브리핑 설정 두 가지를 묻고 `open`을 부른 뒤 감시를 켠다([monitor.md](references/monitor.md)). `open`은 대상 저장소 배타성을 검사하고 `ACTIVE`에 인스턴스 줄을 멱등 추가한다.
2. **단계를 돌린다.** `status`의 "스스로 할 수 있는 일"을 위에서부터 한다. 단계마다 새 수행자에게 수행자 지시문을 넘긴다([monitor.md](references/monitor.md)). 활성 캠페인이 둘 이상이면 `--instance <이름>`(또는 `PM_INSTANCE`)을 준다.
3. **gate를 돌린다.** 묶음의 구성원이 `change`를 모두 끝내면 `gate run`을 부른다. 실패하면 원인을 가려 그 cell을 `cell reopen`으로 다시 연다([gate.md](references/gate.md)).
4. **검토는 필요할 때만 받는다.** 검토 표시가 있는 cell은 단계를 마친 뒤 새 맥락 검토를 한 번 받는다(`review record`).
   - clean이면 gate 통과와 함께 닫힌다. gate가 이미 통과해 있으면 `cell close`로 닫는다.
   - 차단이 있으면 고친 뒤에만 1회를 더한다. 상한은 1회차를 포함한 전체 회차의 최대치이고, 채울 수가 아니다.
   - 사람이 남은 차단을 받아들이면 `cell close --accept-ref`로 닫는다. 받아들인 검토는 clean처럼 서므로 다시 검토하지 않는다.
   - 승인·결정 기록은 뜻으로 판정한다. 바이트·글자 차이는 지적하지 않는다.
   - 규칙의 정본은 `campaigns/README.md` 끝내는 규칙이다.
5. **방향을 조정한다.** 일이 달라지면 `cell add`, `cell cancel`, `cell move`로 구성을 바꾼다. 후보가 둘 이상이면 실제로 실행해 비교한다([direction.md](references/direction.md)).
6. **마지막 전체 검증을 돌린다.** 모든 묶음이 통과하거나 멈추거나 취소되면 `final run`을 부른다.
7. **닫는다.** 결과를 과업의 checklist에 적는다. 멈춘 cell과 gate에서 확인되지 않은 검사는 그 상태 그대로 적는다. 감시를 켰으면 닫기 전에 `watch uninstall --apply`를 부른 뒤 `close`로 캠페인을 닫아 `ACTIVE`에서 자기 줄만 지우고 세션 바인딩을 해제한다.

세션을 다른 세션이나 다른 하네스로 이어받을 때는 `status`로 현황을 확인한 뒤 사용자 승인 근거(`--ref`)를 붙여 `session handover`로 소유권을 명시 이관한다(자동·묵시 인계 금지). 기존 세션이 살아 있으면 `session handover request`로 양보를 요청하고, 기존 세션이 `session yield`로 양보를 확정한 뒤 `session handover complete`로 이관한다. 이관 뒤 구 세션은 `fencing_token` 불일치(`session-fenced`)로 차단된다. 바인딩 없는 단일 캠페인에서 종료 훅 카운터만 비우려면 `monitor reset`을 쓴다. `status`가 활성 캠페인이 없다며 일시정지한 캠페인을 보이면, 사람이 재개를 정했을 때만 `resume`한다.

**일시정지는 사람이 정한다.** 다른 캠페인을 먼저 해야 할 때 사용자의 결정으로 `pause`하고, 재개도 사용자의 결정으로 한다. 사유에 그 결정이 기록된 곳을 적는다. `pause`는 `ACTIVE`에서 자기 줄만 지우고 세션 바인딩을 해제하므로 다른 대상 저장소의 병렬 캠페인에는 영향을 주지 않는다. 일시정지한 동안의 시간은 단계 시간 예산에 세지 않는다. 일시정지한 캠페인을 닫으려면 먼저 재개한다.

## 명령

`<이 스킬의 경로>/target/release/pm [--campaigns <폴더>] [--instance <이름>] [--executor <실행자>] <명령>`

프로젝트 루트에서 부른다. 프로젝트 루트는 스킬 폴더가 `<루트>/.claude/skills/`, `<루트>/.agents/skills/`, `<루트>/skills/` 중 하나에 있으면 그 `<루트>`이고, 그 밖이면 현재 폴더다(환경 변수 `PM_PROJECT_ROOT`가 우선한다). `--campaigns`의 기본값은 루트의 `campaigns/`다(환경 변수 `PM_CAMPAIGNS_DIR`). `--instance`(환경 변수 `PM_INSTANCE`)를 생략하면 `ACTIVE`가 정확히 1줄일 때 그 인스턴스를 고르고, 0줄이거나 2줄 이상이면 `--instance`를 요구한다(훅 명령, `status --all`, `watch overview`, `resume`, `session list`, `resource list`, `resource status`, `coord list`는 전역 동작). 실행기가 돌리는 `proof.check`와 검사 명령 환경에는 `PM_INSTANCE`와 `PM_CAMPAIGNS_DIR`가 자동 주입된다. `--executor`에는 실제 실행자(하네스, 모델)를 적는다(환경 변수 `PM_EXECUTOR`). 출력은 JSON이다. 종료 코드는 성공 0, 검사 실패나 거절 1, 사용법 오류나 읽을 수 없는 입력 2다.

| 명령 | 하는 일 |
|---|---|
| `open [--briefing-on-phase true\|false] [--briefing-every-minutes <분>] [--briefing-every-hours <수>] [--harness claude\|codex\|agy] [--session <id>] [--pid <번호>]` | 선언과 대상 저장소 배타성을 확인하고 캠페인을 열어 `ACTIVE`에 추가한다. `--harness`를 주면 세션도 1:1 바인딩한다. 분 값이 시간 값보다 우선한다 |
| `close [--reason <사유>]` | 캠페인을 닫는다. 감시 작업자를 멈추고 `campaign-close`를 남기며 `ACTIVE`에서 자기 줄을 지우고 세션 바인딩을 해제한다. 마지막 전체 검증이 통과하지 않았으면 `--reason`이 필요하다 |
| `briefing set [--every-minutes <분>] [--on-phase true\|false] --ref <근거>` | 연 캠페인의 브리핑 설정을 바꾼다 |
| `policy set [--cell-changes ask\|auto] [--worker-permission <값>] --ref <근거>` | 사용자의 결정으로 cell 변경 방식과 작업자 권한을 정한다 |
| `approval add --kinds <종류,...> --cell <cell> --ref <근거>`, `approval revoke <id> --reason <사유>` | 사용자의 사전승인을 기록하고 거둔다 |
| `watch bind\|install\|uninstall\|doctor\|listen\|wait\|claim\|pause\|resume\|tick\|overview` | 감시기와 다중 캠페인 통합 개요([watch.md](references/watch.md)) |
| `session bind --harness claude\|codex\|agy [--session <id>] [--pid <번호>]`, `session unbind`, `session list` | 1세션 1캠페인 원장(`campaigns/_sessions.json`)에 세션을 묶거나 해제·조회한다(`--instance` 지원) |
| `session bind-delegate --harness claude\|codex\|agy --session <id>` | 서브에이전트의 명시적 세션 ID를 부모 캠페인에 1:1 위임 등록한다(와일드카드 금지) |
| `session yield --harness claude\|codex\|agy [--session <id>]` | 인계 요청을 받은 기존 세션이 작업을 멈추고 양보를 확정한다 |
| `session handover [request\|complete] --harness claude\|codex\|agy [--session <id>] --ref <근거> [--mode auto\|dead\|live] [--pid <번호>]` | 사용자 승인 근거(`--ref`)로 교차 세션·하네스 소유권을 명시 이관하고 `fencing_token`을 올린다 |
| `resource lease <자원> --cell <cell> [--ttl-seconds <초> \| --ttl-minutes <분>] [--pid <번호>] [--unit <유닛>] [--remote-ref <참조>] [--priority <정수>]` | 공유 자원을 임대한다. 점유 중이면 대기 큐에 올리고, 만료됐더라도 보유자가 살아 있으면 자동 회수하지 않는다 |
| `resource heartbeat <자원> [--ttl-seconds <초> \| --ttl-minutes <분>]` | 보유 중인 공유 자원 임대의 만료 시각을 연장한다 |
| `resource release <자원> [--reason <사유>] [--force-ref <근거>]`, `resource yield <자원> --to <camp-id> --reason <사유> [--ref <근거>]` | 자원을 반납(또는 승인 강제 회수)하거나 대상 캠페인에 명시 양보한다 |
| `resource list`, `resource status [<자원>]` | 공유 자원의 보유자·만료·생존 여부·대기 큐를 조회한다 |
| `coord add --to <camp\|all> --kind conflict\|yield\|preempt\|handover-request\|decision --text <글> [--ref <근거>]`, `coord ack <id>`, `coord list [--campaign <camp>] [--kind conflict\|yield\|preempt\|handover-request\|decision] [--unacked]` | 캠페인 간 조정 원장(`campaigns/_coord/decisions.jsonl`)에 결정을 추가·확인·조회한다 |
| `pause --reason <사유>` | 닫지 않고 자리를 비운다. `campaign-pause` 사건을 남기고 `ACTIVE`에서 자기 줄만 지우며 세션 바인딩을 해제한다. gate나 마지막 전체 검증이 실행 중이면 거절한다 |
| `resume <camp-id> --reason <사유>` | 대상 저장소 배타성을 확인한 뒤 일시정지한 캠페인을 `ACTIVE`에 다시 추가한다. `campaign-resume` 사건을 남기고 정체 카운터를 비운다. 그 캠페인이 일시정지가 아니거나 같은 대상 저장소가 활성이면 거절한다 |
| `status [--all]` | 상태, 스스로 할 수 있는 일, 기다리는 결정, `STALE`인 통과, 세션·인계·공유 자원·선택 스킬·브리핑 때를 보인다. `--all`은 활성 캠페인 전체를 한 번에 보인다 |
| `phase start\|close\|retry <cell> <phase>` | 단계를 시작한다, 증명 명령을 실행해 닫는다, 정체한 단계를 다시 시작한다. `phase close --attempt <번호>`는 그 시도일 때만 닫는다 |
| `gate run <group> [--force <검사> --reason <사유>]` | 묶음의 검사와 `run.plan`을 가진 `verify` 셀을 규칙대로 돌린다 |
| `gate reopen <group> --reason <사유>` | 통과한 gate를 다시 연다 |
| `final run [--force <검사> --reason <사유>]` | 마지막 전체 검증을 돌린다 |
| `check invalidate <검사> --reason <사유>` | 그 검사의 지금까지의 영수증과 덮음을 무효로 한다 |
| `explore open --cell <cell> --reason <사유>` | 후보를 실제로 실행해 비교하는 방향 조정을 연다 |
| `check run <검사> --explore <id> --target <작업 트리>` | 후보의 작업 트리에서 검사 하나를 돌린다 |
| `explore close <id> --selected <후보> --ref <근거>` | 고른 결과를 사건으로 남긴다 |
| `cell add <spec.json> [--ref <근거>]` | 새 cell을 만든다(`type_enforced: true`이면 `type` 필수) |
| `cell cancel\|reopen\|stop <cell> --reason <사유>` | 취소한다, `change`를 다시 연다, 멈춘다. `cell cancel`은 `--ref <근거>`도 받는다 |
| `cell move <cell> <group> --reason <사유> [--checks <id,...>]` | 묶음을 옮긴다 |
| `cell resume <cell> --ref <근거>` | 사용자의 승인으로 멈춘 cell을 다시 연다 |
| `cell close <cell> [--accept-ref <근거>]` | 서 있는 검토가 clean이거나 받아들인 cell을 닫는다. `--accept-ref`는 사람이 남은 차단을 받아들였을 때 쓴다(`stopped` cell에도 쓴다. gate가 통과해 있지 않으면 cell을 `open`으로 돌리고 gate 통과 때 닫는다) |
| `type set <cell> <build\|verify\|diagnose\|measure> --reason <사유>` | cell의 `type`을 설정하고 닫힌 모순 목록을 검증한다([verify.md](references/verify.md)) |
| `type backfill [--apply]` | `type`이 없는 cell을 분류한다. 기본은 dry-run이고 `--apply` 시 모호하지 않은 제안만 적용한다 |
| `verify plan <cell> [--full --reason <사유>] [--overlay-ref <경로>] [--source-commit <rev>] [--harness-commit <rev>]` | `verify` 셀의 항목 단위 실행 계획(`plans/<cell>/<n>/`)을 세운다(3단 코드 변동 판별·오버레이 비교) |
| `verify close <cell> [--out <경로>] --ref <근거> [--plan <n>] [--manifest <M> [--manifest-root <R>]] [--stats <J>] [--allow-extra]` | 실행 결과를 회수해 항목 영수증·커버리지 sidecar·색인을 기록한다(계획 밖 항목은 기본 거절) |
| `index rebuild` | 모든 `receipts/*/*.json`으로 `receipts-index.jsonl`을 결정론적으로 재생성한다 |
| `history --item <id> [--axis k=v]... [--cell <cell>]` | 색인에서 항목의 시간순 이력을 조회한다 |
| `receipts import <cell> --out <경로> --ref <근거> [--source-commit <rev>] [--harness-commit <rev>] [--manifest <M> [--manifest-root <R>]]` | 과거 실행 결과를 씨앗 영수증(`imported: true`)으로 입고한다 |
| `review record <cell> <review.json>` | 검토 결과를 사건으로 남긴다. 단계가 끝나지 않았거나(`cell-not-settled`), 서 있는 검토가 clean이거나(`review-not-needed`), 서 있는 차단을 아직 고치지 않았으면(`fix-first`) 거절한다 |
| `hitl open (--cell <cell> \| --group <group> \| --final) --kind <종류> --question <물음>` | 결정을 사람에게 넘긴다 |
| `hitl answer <id> --ref <근거> [--allow]` | 사용자의 답을 기록한다 |
| `event <json>` | 그 밖의 사건을 한 줄 남긴다 |
| `brief [--done <경로>]` | 브리핑에 쓸 사실을 낸다 |
| `metrics` | 검사 실행 수, 재사용·덮임 수와 비율, gate별 시간, 감시 지표(진척 없던 시간, 정체와 회복, 작업자 실행 수)를 낸다 |
| `monitor reset` | 정체 카운터와 세션 묶음을 지운다 |
| `stop-hook --harness claude\|codex\|agy`, `post-tool-hook --harness claude\|codex\|agy`, `pre-tool-hook --harness claude\|codex\|agy` | 하네스의 종료 훅, 도구 사용 후 훅, 도구 사용 전 훅(`PreToolUse`: 펜싱·인계 대기·선택 스킬 및 MCP 런타임 격리)에서 부른다([hooks.md](references/hooks.md)) |
| `init [--harness claude\|codex\|agy\|both\|all] [--apply]` | 루트에 `campaigns/`(README·`_template`)와 훅 설정(`Stop`, `PostToolUse`(Claude·Codex), `PreToolUse`(3종 모두))을 깐다(`both`는 Claude+Codex, `all`은 Antigravity CLI 포함 3종). 기본은 무엇을 만들지 보이기만 한다. 있는 파일은 고치지 않는다 |

## 설치

1. 스킬 폴더 전체를 `.claude/skills/progress-monitor/`(Claude Code) 또는 `.agents/skills/progress-monitor/`(Codex·Antigravity CLI)에 둔다. 여러 하네스를 함께 쓰면 한쪽에 두고 다른 쪽은 디렉터리 심볼릭 링크로 잇는다.
2. 스킬 폴더 안에서 `cargo build --release --locked`로 실행 파일을 빌드한다. 빌드하지 않으면 명령과 종료 훅이 실패한다.
3. 루트에서 `<스킬 폴더>/target/release/pm init`으로 만들 것을 보고, `--apply`로 만든다(Antigravity CLI까지 함께 깔려면 `--harness all`).
4. `<스킬 폴더>/target/release/check_campaign`으로 틀을 검사하고, 다중 캠페인 교차 정합은 `<스킬 폴더>/target/release/check_campaign --cross`로 확인한다.

## 참조 문서

필요한 것만 읽는다.

- [gate.md](references/gate.md): 검증 묶음, 영수증, 재사용과 덮임, 강제 재실행, 마지막 전체 검증, 상태와 전이.
- [verify.md](references/verify.md): 셀 종류(`type`), 항목 단위 `verify plan`/`verify close`, 3단 코드 변동 판별, 오버레이 비교, 커버리지 sidecar, 색인·`history`·`receipts import`, `gate run` 연계.
- [monitor.md](references/monitor.md): 단계 위임과 인계, 지시문 틀, 정체, 브리핑.
- [watch.md](references/watch.md): 감시기의 상태, 메시지, 재개 사다리와 상한, 다중 캠페인 관측(`watch overview`), 권한, 사전승인, 끄는 법, 한계.
- [direction.md](references/direction.md): 방향 조정과 사람에게 넘김.
- [hooks.md](references/hooks.md): 하네스별 종료 훅, 도구 사용 후 훅, 도구 사용 전 훅(`PreToolUse`) 설치와 세션 라우팅(Claude Code, Codex, Antigravity CLI).
- [contract.md](references/contract.md): 캠페인이 프로젝트 규칙에 기대하는 최소 계약(1계층 문서, 승인, 수용, 다중 캠페인·자원·격리).
- 루트의 `campaigns/README.md`: 파일의 구조와 형식(패키지 사본은 `assets/campaigns/README.md`).

## 한계

- 실행기와 lint는 신뢰 경계가 아니다. 파일의 소유자가 손으로 고쳐 상태를 꾸미는 것을 막지 못한다.
- 덮음 선언이 옳은지(넓은 검사가 정말 좁은 검사를 포함하는지)는 선언한 사람의 책임이다.
- 종료 훅은 메인 에이전트가 턴을 끝낼 때만 불린다. 쉬는 세션과 닫힌 창은 감시기를 켠 캠페인에서만 이어진다. 컴퓨터가 꺼지면 아무것도 돌지 않는다.
- 내부 회귀 테스트: 스킬 폴더 안에서 `cargo test --locked`.
