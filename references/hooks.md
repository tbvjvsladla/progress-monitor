# 훅 설치

훅은 셋이다.

| 훅 | 하네스 이벤트 | 하는 일 |
|---|---|---|
| `stop-hook` | 종료(`Stop`, 3종 모두) | 현재 세션에 바인딩된 활성 캠페인에 스스로 할 수 있는 일이 남아 있으면 종료를 막고 다음 일을 알려 준다. 인계 대기(`handover-request`) 중이면 즉시 중단·양보를 지시한다. 규칙은 [monitor.md](monitor.md)의 "정체"에 있다 |
| `post-tool-hook` | 도구 사용 후(`PostToolUse`, `init`은 Claude Code·Codex에 생성; 파서는 `agy`도 수용) | 감시를 켠 캠페인에서 묶은 세션의 긴 턴에 브리핑, 정체 알림, 작업자 실행 중 안내, 인계 양보 또는 `session-fenced` 통지를 끼워 넣는다([watch.md](watch.md)). 그 밖에는 아무것도 출력하지 않는다 |
| `pre-tool-hook` | 도구 사용 전(`PreToolUse`, 3종 모두) | ① `fencing_token`으로 차단된 구 세션(`session-fenced`) 거부, ② 인계 대기(`handover-request`) 구 세션의 `session yield` 외 도구 호출 거부, ③ `skill-activation.yaml`과 바인딩 캠페인의 `activation.json`(선택 스킬 정본 매니페스트)을 대조해 비허용 선택 스킬과 그 MCP 서버 호출을 런타임에서 거부한다 |

- 훅 설정은 **추적하지 않는 로컬 파일**에 둔다. 추적하는 설정에는 훅을 두지 않는다. 저장소를 받은 사람의 세션이 뜻하지 않게 막히지 않게 하기 위해서다.
- `campaigns/ACTIVE`는 여러 줄일 수 있다. `stop-hook`과 `post-tool-hook`은 페이로드의 `(harness, session_id|conversationId)`로 `campaigns/_sessions.json`을 조회해 **그 세션에 바인딩된 캠페인 1개만** 처리한다. 미바인딩 세션이나 다른 세션에 바인딩된 캠페인에는 간섭하지 않는다(`ACTIVE`가 1줄이고 아직 미바인딩인 단일 캠페인 하위 호환만 유지).
- `campaigns/ACTIVE`가 없으면 `stop-hook`과 `post-tool-hook`은 아무것도 하지 않고 파일도 쓰지 않는다(Claude Code·Codex는 빈 출력, Antigravity CLI는 `{}`). 일시정지(`pause`)나 종료(`close`)는 `ACTIVE`에서 자기 줄만 지우고 세션 바인딩을 해제하므로 다른 병렬 캠페인의 훅 동작을 끊지 않는다.
- 훅 때문에 세션이 끝나지 않으면 해당 캠페인 줄을 `campaigns/ACTIVE`에서 지우거나 `close`/`pause`로 정리한다.
- 훅은 어떤 경우에도 종료 코드 0으로 끝난다. 안에서 오류가 나면 막지 않는다(`pre-tool-hook`은 Antigravity CLI에서 `{"decision": "allow"}`로 fail-open한다).
- 아래 `Stop`·`PostToolUse`·`PreToolUse` 형식은 각 하네스의 공식 계약에 맞춰 확인한 것이다. 하네스가 바뀌면 다시 확인한다.
- `pm init --apply`는 훅 파일이 없을 때만 아래 내용으로 만든다(`--harness` 기본 `both`는 Claude Code와 Codex, `agy`는 Antigravity CLI, `all`은 셋 모두). 파일이 있으면 고치지 않고 넣을 조각을 출력한다. 이전 설치본은 `init`을 다시 부르고 출력의 `post_tool`(Claude Code·Codex)이나 `pre_tool`(3종 모두)이 `missing`이면 조각의 빠진 항목을 직접 더한다. 조각의 경로는 실제 스킬 위치로 채워진다. 아래 예시는 `.claude/skills/progress-monitor/`에 둔 경우다.
- 훅은 빌드한 실행 파일 `<스킬 폴더>/target/release/pm`을 부른다. 설치 계약: 스킬 폴더를 복사한 뒤 그 안에서 `cargo build --release --locked`를 한 번 돈다. 빌드하지 않은 설치에서는 실행 파일이 없어 훅 명령이 셸에서 127로 실패한다.

## 선택 스킬·MCP 런타임 격리 (`pre-tool-hook`)

`skill-activation.yaml`이 프로젝트 루트에 있을 때 동작한다.

1. **허용 집합 계산**: 현재 `(harness, session_id|conversationId)`에 바인딩된 활성 캠페인이 있으면 그 캠페인의 `activation.json`(`mode: "manifest"`와 v1.5.0 `state: "open"` 모두 지원)의 `requested`를 허용 집합 `A`로 두고, 미바인딩이면 `A = ∅`로 둔다. 선택 스킬 전체 집합 `O = keys(skill-activation.yaml:skills)`에 대해 비허용 집합 `D = O \ A`를 계산한다.
2. **스킬 차단**: 도구 호출이 ① `Skill` 도구(`skill`/`use_skill`/`invoke_skill`)로 `s ∈ D`를 호출하거나, ② 파일 읽기·편집·명령 도구(Claude Code의 `Read`·`Bash`, Codex의 `exec_command`, Antigravity CLI의 `read_file`·`run_command` 등) 인자에 `skills/<s>/` 경로(`s ∈ D`)가 직접 포함되면 거부한다.
3. **MCP 차단 (Level 2)**: 도구 이름 또는 MCP 서버 인자가 비허용 선택 스킬 `s ∈ D`에 매핑된 `mcp.server`에 해당하면 거부한다. 매칭 대상은 Claude Code·Codex의 `mcp__<server>__*`·`<server>:*`와, Antigravity CLI의 `mcp_tool`(`CORTEX_STEP_TYPE_MCP_TOOL` 소문자화)·`call_mcp_tool`의 `ServerName`/`serverName`/`server` 필드다.
4. **동일 세션 즉시 활성화**: `open --harness ...` 또는 `session bind` 직후 `campaigns/_sessions.json`에 즉시 반영되므로 세션을 재시작하지 않고 다음 도구 호출부터 허용된 선택 스킬(`skills/<s>/SKILL.md`)과 MCP 도구를 바로 쓸 수 있다.
5. **서브에이전트 접근 모델**:
   - **Claude Code**: 서브에이전트가 부모 `session_id`를 공유하므로 부모 캠페인의 허용 집합 `A`를 자동 상속한다.
   - **Codex**: 서브에이전트 rollout의 `session_meta.parent_thread_id`로 부모 세션을 추적해 부모 캠페인의 `A`를 자동 상속한다.
   - **Antigravity CLI**: 서브에이전트는 별도의 `conversationId`를 가진다. 백그라운드 작업자는 `PM_WORKER=1`과 `PM_INSTANCE=<camp-id>`로 해당 캠페인의 `A`를 쓰고, 대화형 서브에이전트는 부모가 `pm session bind-delegate --instance <camp-id> --harness agy --session <child_conversation_id>`로 1:1 위임 등록하거나 정본 `SKILL.md` 원문을 지시문에 인라인 전달한다. 전역·와일드카드 위임은 금지한다.

## Claude Code

`.claude/settings.local.json`에 더한다. 이 파일은 Claude Code가 로컬 설정으로 다루며 Git이 무시하게 둔다.

```json
{
  "hooks": {
    "Stop": [
      {
        "hooks": [
          {
            "type": "command",
            "command": "\"${CLAUDE_PROJECT_DIR}/.claude/skills/progress-monitor/target/release/pm\" stop-hook --harness claude",
            "timeout": 30
          }
        ]
      }
    ],
    "PostToolUse": [
      {
        "hooks": [
          {
            "type": "command",
            "command": "\"${CLAUDE_PROJECT_DIR}/.claude/skills/progress-monitor/target/release/pm\" post-tool-hook --harness claude",
            "timeout": 30
          }
        ]
      }
    ],
    "PreToolUse": [
      {
        "matcher": "*",
        "hooks": [
          {
            "type": "command",
            "command": "\"${CLAUDE_PROJECT_DIR}/.claude/skills/progress-monitor/target/release/pm\" pre-tool-hook --harness claude",
            "timeout": 30
          }
        ]
      }
    ]
  }
}
```

- `Stop` 훅은 표준 입력으로 `session_id`, `stop_hook_active`, `background_tasks` 등을 받는다. 다음 일을 알려 줄 때는 `{"hookSpecificOutput": {"hookEventName": "Stop", "additionalContext": "..."}}`를, 정체·인계 양보 요청일 때는 `{"decision": "block", "reason": "..."}`를 낸다. 아무것도 출력하지 않으면 종료를 허용한다.
- `PreToolUse` 훅이 도구 호출을 거부할 때는 `{"hookSpecificOutput": {"hookEventName": "PreToolUse", "permissionDecision": "deny", "permissionDecisionReason": "..."}}`를 낸다. 허용 시에는 아무것도 출력하지 않는다.
- Claude Code는 `Stop` 훅이 연속으로 이어 가게 하는 횟수에 자체 상한(8회)을 둔다. 실행기의 `stop_block_cap`(기본 6)이 그보다 먼저 풀어 준다.
- 종료 훅은 메인 에이전트에서만 불린다. 사용자가 중단하면 불리지 않는다.
- 실행 중인 세션은 설정 파일의 변경을 대개 스스로 읽는다. 읽지 않으면 새 세션에서 확인한다.

## Codex

`.codex/hooks.json`에 더한다. 이 파일은 `.gitignore`에 넣어 로컬로 둔다.

```json
{
  "hooks": {
    "Stop": [
      {
        "hooks": [
          {
            "type": "command",
            "command": ".claude/skills/progress-monitor/target/release/pm stop-hook --harness codex",
            "timeout": 30
          }
        ]
      }
    ],
    "PostToolUse": [
      {
        "hooks": [
          {
            "type": "command",
            "command": ".claude/skills/progress-monitor/target/release/pm post-tool-hook --harness codex",
            "timeout": 30
          }
        ]
      }
    ],
    "PreToolUse": [
      {
        "matcher": "*",
        "hooks": [
          {
            "type": "command",
            "command": ".claude/skills/progress-monitor/target/release/pm pre-tool-hook --harness codex",
            "timeout": 30
          }
        ]
      }
    ]
  }
}
```

- 프로젝트의 훅은 신뢰한 프로젝트에서만 읽는다. 새 훅은 시작할 때 뜨는 검토 화면이나 `/hooks`에서 사용자가 신뢰한다. **검토하지 않은 훅은 알림 없이 건너뛴다.** `watch doctor`가 `unproven`으로 보인다. 에이전트가 신뢰를 대신 승인하지 않는다.
- `Stop` 훅에서 막을 때는 `{"decision": "block", "reason": "..."}`를 표준 출력에 낸다. 다음 일을 알려 줄 때도 같은 형식을 쓴다.
- `PreToolUse` 훅이 도구 호출을 거부할 때는 `{"hookSpecificOutput": {"hookEventName": "PreToolUse", "permissionDecision": "deny", "permissionDecisionReason": "..."}}`를 낸다. 허용 시에는 아무것도 출력하지 않는다.
- Codex의 훅 입력에는 백그라운드 작업 목록이 없다. 백그라운드 작업이 도는 동안 막지 않는 예외는 적용되지 않는다.
- 종료 훅과 도구 사용 후 훅의 발화는 Codex 0.179.0에서 확인했다. 판이 다르면 새 세션에서 한 번 확인한다.

## Antigravity CLI

`.agents/hooks.json`에 더한다. 이 파일은 `.gitignore`에 넣어 로컬로 둔다. 최상위 키는 훅 이름 객체(`progress-monitor`)다. `Stop`은 평면 핸들러 배열이지만 **`PreToolUse`는 반드시 `matcher`를 가진 그룹형 배열**로 등록한다. 훅 명령의 작업 디렉터리는 `hooks.json`이 있는 `.agents/`이므로 `.claude/skills/progress-monitor/`에 둔 실행 파일은 `../.claude/skills/progress-monitor/target/release/pm`으로, `.agents/skills/progress-monitor/`에 둔 실행 파일은 `skills/progress-monitor/target/release/pm`으로 가리킨다(심볼릭 링크·탐색 경로 기준이며 `pm init`이 실제 위치로 자동 계산한다).

```json
{
  "progress-monitor": {
    "Stop": [
      {
        "type": "command",
        "command": "../.claude/skills/progress-monitor/target/release/pm stop-hook --harness agy",
        "timeout": 30
      }
    ],
    "PreToolUse": [
      {
        "matcher": "*",
        "hooks": [
          {
            "type": "command",
            "command": "../.claude/skills/progress-monitor/target/release/pm pre-tool-hook --harness agy",
            "timeout": 30
          }
        ]
      }
    ]
  }
}
```

- `Stop` 훅은 표준 입력으로 camelCase 필드(`conversationId`, `fullyIdle`, `terminationReason`, `continuationActive` 등)를 받는다.
- `terminationReason`이 `NO_TOOL_CALL`(또는 빈 값)이 아닌 종료(`USER_CANCELED`, `ERROR`, `MAX_INVOCATIONS`, `MAX_FORCED_INVOCATIONS`, `MAX_TOKEN_BUDGET_EXCEEDED` 등)는 세션을 바인딩하거나 막지 않고 `{}`를 돌려준다.
- 백그라운드 작업이 남아 있으면(`fullyIdle: false`) 단계 시간 예산 초과 전까지 `{}`를 돌려줘 종료를 막지 않는다.
- `Stop` 훅에서 계속 이어 가게 할 때는 `{"decision": "continue", "reason": "..."}`를, 종료를 허용할 때는 `{}`를 표준 출력에 낸다.
- `PreToolUse` 훅에서 거부할 때는 `{"decision": "deny", "reason": "..."}`를, 허용할 때는 `{"decision": "allow"}`를 표준 출력에 낸다.
- 실행기의 `stop_block_cap`(기본 6)과 상태 변화 감시로 연속 차단을 제한하고, 호스트가 `MAX_FORCED_INVOCATIONS`로 종료를 알리면 즉시 `{}`로 종료를 허용한다.

## 감시를 켠 캠페인의 종료 훅

- gate·마지막 검증이 도는 동안, 작업자나 등록한 대기가 살아 있는 동안, `watch pause`나 사용자 중단 상태에서는 종료를 막지 않는다. gate·마지막 검증은 감시를 켜지 않아도 같다.
- 감시기가 이어받을 수 있으면(이 세션이 묶였고, 마지막 점검이 점검 간격의 2배 이내이며, 일시정지와 실행자 실패가 아니다) 상태 변화 없이 2번 막은 뒤 알림 없이 놓는다.
- 그 밖에는 `stop_block_cap`에서 놓아주고 사람에게 알린다.

## 확인하는 법

1. 훅을 설치한다(`pm init --harness all --apply` 또는 출력된 `snippet` 반영).
2. `pm --instance <camp-id> session bind --harness <하네스> --session <id>`로 세션을 묶은 뒤, 활성 캠페인에 할 일이 남은 상태에서 턴을 끝낸다. 훅이 돌려준 글(다음 일과 명령)이 보이면 `Stop` 훅이 발화한 것이다.
3. 미선택 선택 스킬 경로 또는 비허용 MCP 서버를 입력으로 `pre-tool-hook --harness <하네스>`를 호출해 거부 JSON이 나오는지 본다.
4. `status`의 `session_binding`과 `monitor`에서 묶인 세션과 막은 횟수를 본다.
5. `close` 또는 `pause`로 해당 캠페인 줄을 `campaigns/ACTIVE`에서 제거한 뒤 턴을 끝내 막히지 않는지 본다.

감시를 켠 캠페인은 `watch doctor`의 `stop_hook`, `post_tool_hook`이 `ok`인지 본다.

세션을 다른 세션이나 다른 하네스로 이어받을 때는 `session handover --harness <하네스> --session <id> --ref <근거>`로 소유권을 명시 이관한다. 바인딩 없는 단일 캠페인의 카운터 초기화에만 `monitor reset`을 쓴다.
