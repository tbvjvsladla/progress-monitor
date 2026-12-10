# 종료 훅 설치

메인 에이전트가 턴을 끝내려 할 때 하네스가 `stop-hook`을 부르게 한다. 훅은 활성 캠페인에 스스로 할 수 있는 일이 남아 있으면 종료를 막고 다음 일을 알려 준다. 규칙은 [monitor.md](monitor.md)의 "정체"에 있다.

- 훅 설정은 **추적하지 않는 로컬 파일**에 둔다. 추적하는 설정에는 훅을 두지 않는다. 저장소를 받은 사람의 세션이 뜻하지 않게 막히지 않게 하기 위해서다.
- `campaigns/ACTIVE`가 없으면 훅은 종료를 막지 않고 파일도 쓰지 않는다(Claude Code·Codex는 빈 출력, Antigravity CLI는 `{}`). 훅을 끄지 않고 캠페인만 닫아도 된다. 일시정지(`pause`)도 `ACTIVE`를 지우므로, 일시정지한 캠페인은 재개할 때까지 훅이 보지 않는다.
- 훅 때문에 세션이 끝나지 않으면 `campaigns/ACTIVE`를 지운다.
- 훅은 어떤 경우에도 종료 코드 0으로 끝난다. 안에서 오류가 나면 막지 않는다.
- 아래 형식은 2026-11-15에 각 하네스의 공식 문서에서 확인한 것이다. 하네스가 바뀌면 다시 확인한다.
- `pm init --apply`는 훅 파일이 없을 때만 아래 내용으로 만든다(`--harness` 기본 `both`는 Claude Code와 Codex, `agy`는 Antigravity CLI, `all`은 셋 모두). 파일이 있으면 고치지 않고 넣을 조각을 출력한다. 조각의 경로는 실제 스킬 위치로 채워진다. 아래 예시는 `.claude/skills/progress-monitor/`에 둔 경우다.
- 훅은 빌드한 실행 파일 `<스킬 폴더>/target/release/pm`을 부른다. 설치 계약: 스킬 폴더를 복사한 뒤 그 안에서 `cargo build --release --locked`를 한 번 돈다. 빌드하지 않은 설치에서는 실행 파일이 없어 훅 명령이 셸에서 127로 실패한다.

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
    ]
  }
}
```

- 훅은 표준 입력으로 `session_id`, `stop_hook_active`, `background_tasks` 등을 받는다.
- 다음 일을 알려 줄 때는 `{"hookSpecificOutput": {"hookEventName": "Stop", "additionalContext": "..."}}`를, 정체일 때는 `{"decision": "block", "reason": "..."}`를 낸다. 둘 다 대화를 이어 가게 한다. 아무것도 출력하지 않으면 종료를 허용한다.
- Claude Code는 훅이 연속으로 이어 가게 하는 횟수에 자체 상한(8회)을 둔다. 실행기의 `stop_block_cap`(기본 6)이 그보다 먼저 풀어 준다.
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
    ]
  }
}
```

- 프로젝트의 훅은 신뢰한 프로젝트에서만 읽는다. 처음에는 하네스의 훅 검토 화면에서 확인해야 한다.
- 막을 때는 `{"decision": "block", "reason": "..."}`를 표준 출력에 낸다. 다음 일을 알려 줄 때도 같은 형식을 쓴다.
- Codex의 훅 입력에는 백그라운드 작업 목록이 없다. 백그라운드 작업이 도는 동안 막지 않는 예외는 적용되지 않는다.
- 이 패키지의 개발 환경에서는 Codex에서의 실제 발화를 확인하지 않았다. 형식만 문서에서 확인했다. 쓰기 전에 새 세션에서 한 번 확인한다.

## Antigravity CLI

`.agents/hooks.json`에 더한다. 이 파일은 `.gitignore`에 넣어 로컬로 둔다. 최상위 키는 훅 이름 객체이며 `Stop`은 평면 핸들러 배열이다. 훅 명령의 작업 디렉터리는 `hooks.json`이 있는 `.agents/`이므로 `.claude/skills/progress-monitor/`에 둔 실행 파일은 `../.claude/skills/progress-monitor/target/release/pm`으로, `.agents/skills/progress-monitor/`에 둔 실행 파일은 `skills/progress-monitor/target/release/pm`으로 가리킨다(`pm init`이 실제 위치로 자동 계산한다).

```json
{
  "progress-monitor": {
    "Stop": [
      {
        "type": "command",
        "command": "../.claude/skills/progress-monitor/target/release/pm stop-hook --harness agy",
        "timeout": 30
      }
    ]
  }
}
```

- 훅은 표준 입력으로 camelCase 필드(`conversationId`, `fullyIdle`, `terminationReason`, `continuationActive` 등)를 받는다.
- `terminationReason`이 `NO_TOOL_CALL`(또는 빈 값)이 아닌 종료(`USER_CANCELED`, `ERROR`, `MAX_INVOCATIONS`, `MAX_FORCED_INVOCATIONS`, `MAX_TOKEN_BUDGET_EXCEEDED` 등)는 세션을 바인딩하거나 막지 않고 `{}`를 돌려준다.
- 백그라운드 작업이 남아 있으면(`fullyIdle: false`) 단계 시간 예산 초과 전까지 `{}`를 돌려줘 종료를 막지 않는다.
- 계속 이어 가게 할 때는 `{"decision": "continue", "reason": "..."}`를, 종료를 허용할 때는 `{}`를 표준 출력에 낸다.
- 실행기의 `stop_block_cap`(기본 6)과 상태 변화 감시로 연속 차단을 제한하고, 호스트가 `MAX_FORCED_INVOCATIONS`로 종료를 알리면 즉시 `{}`로 종료를 허용한다.

## 확인하는 법

1. 훅을 설치한다.
2. 활성 캠페인에 할 일이 남은 상태에서 턴을 끝낸다. 훅이 돌려준 글(다음 일과 명령)이 보이면 발화한 것이다.
3. `status`의 `monitor`에서 묶인 세션과 막은 횟수를 본다.
4. `campaigns/ACTIVE`를 지우고 턴을 끝내 막히지 않는지 본다.

세션을 바꿔 이어받을 때는 `monitor reset`을 한 번 한다. 훅은 처음 부른 세션에만 작용한다.
