APPROVED (2026-12-15). Amendments agreed with the user after the draft below:

1. Inbound paths mirror the native Codex backend: `POST /backend-api/codex/responses` and `POST /backend-api/codex/responses/compact` (not `/v1/codex/...`); the CPA plugin sets `base_url = https://<pokrov-host>/backend-api/codex`. The upstream path to LiteLLM is independent (`provider.base_url` + `upstream_path: /responses`).
2. Per-provider override of `upstream_auth_mode` is in scope: a provider-level field (default = global `auth.upstream_auth_mode`) so one Pokrov instance serves both the CPA passthrough leg and static-key providers. Existing installations keep their behavior unless the field is set. Exact YAML key is fixed by the implementation plan.
3. The CPA-side plugin changes (`metadata.GitHubRepository`, injecting `X-Pokrov-Api-Key` instead of `X-Litellm-Api-Key`, new `base_url`) are the user's separate repository and are NOT part of the Pokrov change.

# Нативный режим Codex Responses: CPA → Pokrov → LiteLLM → ChatGPT

## 1. Цель и согласованные требования

Сохранить балансировку по OAuth-аккаунтам в CPA, но пропускать запросы и ответы через политики безопасности Pokrov и корпоративный LiteLLM.

```text
Клиент → CPA (выбор OAuth-аккаунта)
             ↓ плагин cpa-chatgpt-upstream
         Pokrov (авторизация, маршрутизация, санитизация)
             ↓
         Корпоративный LiteLLM → ChatGPT
```

- CPA отвечает за OAuth, обновление токенов, балансировку и переключение аккаунтов.
- Pokrov отвечает за защиту данных, маршрутизацию и корпоративный ключ LiteLLM.
- LiteLLM проверяет корпоративный ключ и использует OAuth-данные выбранного аккаунта.
- Без форка CPA, HTTP CONNECT, перехвата TLS, собственной CA и изменения системного trust store.

## 2. P0 — Способ интеграции и совместимость

**Предлагаю отдельный вход для нативного Codex**, поскольку плагин уже умеет менять `base_url`:

| Вход Pokrov | Назначение |
|---|---|
| `POST /backend-api/codex/responses` | Нативные Responses JSON и SSE |
| `POST /backend-api/codex/responses/compact` | Нативная компактизация контекста |
| `POST /v1/responses` | Существующая совместимость Responses → Chat, без изменений |
| `POST /v1/chat/completions` | Существующий контракт, без изменений |

В плагине `base_url = https://pokrov.example/backend-api/codex`. CPA сам добавляет `/responses` или `/responses/compact`.

Отдельный путь исключает случайное преобразование Codex-запроса в Chat и передачу OAuth-токена неподходящему провайдеру при ошибке маршрутизации.

Текущая нормализация оставляет только минимальный набор полей, теряя остальные, включая tools (`crates/pokrov-proxy-llm/src/normalize/responses.rs:24–84`). Текущий SSE-конвертер создаёт текстовые дельты, но не полноценный нативный поток (`crates/pokrov-proxy-llm/src/stream.rs:117–165`). Поэтому новый режим не использует эти преобразования.

## 3. P0 — Конфигурация

Предлагаемое расширение — одно поле `codex_passthrough: bool` с `#[serde(default)]` в `LlmProviderConfig` (`crates/pokrov-config/src/model/llm.rs:27–45`), передаваемое в `ProviderRecord` и `RouteResolution`.

```yaml
security:
  api_keys:
    - key: env:POKROV_CPA_API_KEY
      profile: strict

auth:
  gateway_auth_mode: api_key
  upstream_auth_mode: passthrough
  allow_single_bearer_passthrough: false

llm:
  providers:
    - id: corporate-litellm
      enabled: true
      codex_passthrough: true
      base_url: https://litellm.corp.example/v1
      upstream_path: /responses
      auth:
        headers:
          X-Litellm-Api-Key: env:LITELLM_API_KEY
      timeout_ms: 120000
      retry_budget: 0
  routes:
    - model: gpt-5.4
      provider_id: corporate-litellm
      output_sanitization: true
  defaults:
    profile_id: strict
    output_sanitization: true
    stream_sanitization_max_buffer_bytes: 1048576
```

Названия модели, URL и таймаут иллюстративны. Вместо `env:` допустим `file:`.

- Для `codex_passthrough: true` требуются HTTPS, режим `passthrough`, отсутствующий статический `auth.api_key`, корпоративный заголовок из secret reference и путь `/responses` по умолчанию. Compact добавляет фиксированный `/compact`.
- Запретить статический `Chatgpt-Account-Id`: он должен соответствовать конкретному OAuth-запросу.
- Остальным провайдерам сохранить текущий default `/chat/completions` (`crates/pokrov-config/src/loader.rs:11,84–93`).
- Авторизация upstream сейчас глобальная (`crates/pokrov-config/src/model/auth.rs:56–79`). Согласовано (поправка 2): добавить per-provider override `upstream_auth_mode` (поле провайдера, default = глобальное значение), чтобы один экземпляр Pokrov обслуживал и плечо CPA (passthrough), и провайдеров на статических ключах. Существующие инсталляции без нового поля не меняют поведение.
- Не вводить универсальный язык переписывания URL, произвольный forwarding заголовков или новый реестр провайдеров.

## 4. P0 — Контракт авторизации и маршрутизации

| Заголовок | CPA → Pokrov | Pokrov → LiteLLM |
|---|---|---|
| `X-Pokrov-Api-Key` | Ключ шлюза из плагина | Никогда |
| `Authorization` | `Bearer <OAuth выбранного аккаунта>` | Тот же OAuth Bearer |
| `Chatgpt-Account-Id` | Идентификатор выбранного аккаунта | Тот же идентификатор |
| `X-Litellm-Api-Key` | Не требуется; входное значение не использовать | Только секрет из конфигурации Pokrov |

Pokrov уже отдаёт приоритет `X-Pokrov-Api-Key` перед Bearer (`crates/pokrov-api/src/auth.rs:17–28`), проверяет его независимо (`middleware/mod.rs:184–212`) и извлекает Bearer для upstream (`handlers/request_context.rs:116–158`).

Новый обработчик требует оба credentials и ровно один непустой `Chatgpt-Account-Id`. При отсутствии, дублировании или некорректном значении — отказ до отправки upstream. Передавать account ID как request-scoped sensitive header, не записывать его в общую конфигурацию маршрута.

Модель разрешается существующей таблицей exact/alias/wildcard (`crates/pokrov-proxy-llm/src/routing.rs:148–230`). Нативный endpoint допускает только явно включённые Codex-провайдеры; обычные endpoints не должны направлять Chat-запросы на Codex-only провайдера. Неизвестный маршрут — ошибка, без fallback напрямую в ChatGPT.

## 5. P0 — Санитизация запросов и JSON-ответов

- Использовать существующие gateway auth, identity, rate-limit и профиль политики (`crates/pokrov-api/src/handlers/responses.rs:22–84`).
- Проверять нативный Responses envelope, не преобразовывая его в `messages`. Сохранять `input`, `instructions`, `tools`, `tool_choice`, `reasoning`, `include`, историю вызовов инструментов и остальные допустимые поля.
- Выполнять `evaluate_with_rehydration` в режиме Enforce над исходным JSON, сохраняя request-scoped карту восстановления и существующую семантику Block (`crates/pokrov-proxy-llm/src/handler/mod.rs:219–285`).
- Строковые JSON-аргументы функций разбирать и санитизировать структурно, затем сериализовать обратно. Не восстанавливать исходные небезопасные значения поверх результата политики.
- Не менять идентификаторы, типы событий и имена инструментов незаметно: конфликт обязательного структурного поля с политикой — отказ. Неподдерживаемая комбинация активных Chat prompt guards с нативным режимом должна отклоняться явно, а не обходить guards (`crates/pokrov-proxy-llm/src/guards/compose.rs:33–38`).
- JSON-ответы, включая compact: убрать секреты маршрута, применить выходную политику при её включении, восстановить разрешённые токены и вернуть нативный envelope без `map_chat_to_responses_envelope` (`crates/pokrov-api/src/handlers/responses.rs:185–224`).

## 6. P0 — Живой нативный SSE

Переиспользовать pull-driven `FrameReader`, ограничение памяти, обработку отмены и `StreamAuditContext` существующего live Chat (`crates/pokrov-proxy-llm/src/stream/frames.rs:1–19,61–104`; `handler/streaming/sanitized.rs:80–177`; `handler/streaming/passthrough/audit.rs:49–77`).

- Не конвертировать события. Сохранять `response.created`, `response.output_item.added`, текстовые и reasoning-дельты, `response.output_item.done`, `response.completed`, `response.incomplete`, `response.failed` и их порядок.
- При `output_sanitization: true`: scrub секретов → проверка политики → восстановление токенов → выдача разрешённых данных. При `false`: scrub секретов и восстановление остаются, выходная проверка политики отключена.
- Для текстовых дельт разделять состояние по item/output/content index. Существующий `CarryKey::ResponsesText` единый (`crates/pokrov-core/src/rehydrate/sse.rs:108–116,271–280`), поэтому недостаточен для чередующихся нативных элементов.
- Для известных секретов и токенов удерживать потенциально незавершённый суффикс между дельтами. Для правил с доказуемо ограниченным контекстом использовать соответствующее окно проверки; не выпускать непроверенный хвост.
- **Аргументы инструментов:** собирать `response.function_call_arguments.delta` отдельно для каждого вызова до завершения аргументов; проверять целый JSON, восстанавливать только строковые значения, выдавать согласованные безопасные аргументы в delta/done и повторных представлениях внутри `output_item.done`/`completed`. Не передавать частично проверенный исполняемый вызов. Буфер ограничен, текстовые ответы не требуют ожидания конца генерации.
- Все повторные полные представления текста и результатов проверяются также: терминальный объект не должен возвращать исходное содержимое в обход проверенных дельт.
- Не создавать фиктивное успешное завершение. При блокировке после HTTP 200 — безопасный `response.failed`, остановка чтения, EOF; при обрыве, невалидном кадре или превышении лимита — контролируемая ошибка без содержимого провайдера. Не повторять запрос после начала выдачи ответа.

## 7. P1 — Размещение и эксплуатационные гарантии

- `pokrov-config`: поле, defaults и валидация; `pokrov-api`: маршруты и отдельный `handlers/codex.rs`; `pokrov-proxy-llm`: нативный handler, upstream dispatch и `stream/responses/`; `pokrov-core`: расширение восстановления только при необходимости разделения состояния.
- Разделять обработку событий, аргументов и терминальных переходов по ответственности; не раздувать существующие файлы. Лимит 350–550 строк, без новых crates, зависимостей или features (`AGENTS.md:55–61,167`).
- Только metadata-only аудит, один терминальный результат на запрос, включая отмену. Не писать OAuth, account ID, ключи, аргументы, содержимое запросов и ответов даже в payload trace нового режима. Не менять существующую семантику аудита (`AGENTS.md:10–14,164–182`).
- Сохранить запрет redirect, статические sensitive headers и отказ при неразрешённом секрете (`crates/pokrov-proxy-llm/src/upstream.rs:354–375`; `routing.rs:267–301`).

## 8. P1 — Критерии приёмки

1. Реальная CPA с плагином и двумя тестовыми OAuth-аккаунтами: LiteLLM получает соответствующие пары Bearer/account ID, один корпоративный ключ и уже санитизированный запрос.
2. Проверить обычный запрос, streaming, compact, tools, параллельные вызовы, reasoning, восстановление токенов, естественные 401/403/429 upstream и корректную реакцию CPA.
3. Проверить получение первого разрешённого события до завершения upstream, разрывы TCP-чанков и SSE-дельт, позднюю блокировку, превышение лимитов, отмену и отсутствие секретов в диагностике.
4. Регрессия старых `/v1/responses`, Chat, BYOK, routing, policy и audit. Измерить P95 накладных расходов ≤50 мс отдельно от генерации провайдера (`AGENTS.md:14,189`).

## 9. Открытые риски

- **P0:** действующая санитизация не обнаруживает произвольные совпадения между разными SSE-событиями (`docs/configuration.md:1251–1265`). Нельзя обещать одновременно неограниченный контекст произвольных детекторов и немедленную выдачу. Для правил, где безопасность префикса нельзя установить, требуется удержание соответствующего логического блока до проверки либо явный отказ, но не молчаливый пропуск.
- **P0:** проверить фактическую поддержку нативных `/responses`, `/responses/compact` и SSE корпоративным LiteLLM; никакая синтетическая Chat-конверсия не считается эквивалентной.
- **P0:** на стороне плагина исправить регистрацию `metadata.GitHubRepository` и заменить инъекцию корпоративного ключа на `X-Pokrov-Api-Key`. Это отдельный пользовательский компонент, не изменение репозитория Pokrov.
- **P1:** лимиты и таймауты измерить на реальном Codex-трафике с большими tool definitions и длинными ответами; соответствие P95 пока не доказано.

**Итог:** новый явно включаемый нативный режим, а не универсальный MITM-прокси. Существующие клиенты и политики остаются на своих текущих путях. Дизайн утверждён пользователем 2026-12-15 (с поправками в шапке документа).

## Amendment — upstream error/quota metadata forwarding (2026-12-16)

On the native Codex path only, upstream 401/403/429 error bodies (bounded to 8192 bytes) and response headers may forward a strictly allow-listed, validated subset: error `type`, `code`, `plan_type`, safe ASCII `message`, integer `resets_at`, `resets_in_seconds`, `limit_window_minutes`, and `retry-after` plus allow-listed `x-codex-*` quota headers (at most 32). Every other provider error field and response header remains unrelayed; logs and audit stay metadata-only (at most the validated error `type` token), `response_metadata_mode` suppression does not remove forwarded provider metadata, and legacy `/v1/*` behavior is unchanged.

## Amendment — per-frame native text streaming (2026-12-17)

On the native Codex path, text, refusal, reasoning text/summary and custom (freeform) tool-call input deltas are released per source frame in source order with the same Chat-live-path semantics in both `output_sanitization` modes: credential scrubbing and reversible-marker restoration keep per-field holdback, and with output sanitization enabled each delta's scrub-safe prefix is policy-evaluated per frame (scrub safe prefix -> policy on the whole scrub-safe text -> restoration holdback -> permitted restoration -> release). A policy regex match straddling two upstream deltas is therefore not detected, identical to the Chat live path (accepted product decision); a match wholly inside one delta is detected even when a holdback cut falls inside it, and a within-frame block emits one fixed `policy_blocked` failure frame and EOF. Repeated full representations (`response.output_text.done`, `response.content_part.done`, `response.output_item.done` items and terminal output items) carry exactly the concatenation of already-released pieces; unseen text in a repeat is evaluated once as a whole, and conflicting repeats, identity rebinding or part-kind conflicts fail closed (`invalid_frame`). Function-call argument deltas keep the buffered decode-based path: the complete call's argument JSON is decoded, scrubbed, policy-evaluated with field paths, restored and re-encoded before release. A streaming variant was reviewed and rejected on 2026-12-17 because per-frame evaluation of serialized fragments loses decoded-domain credential scrubbing, marker restoration and field-scoped rule paths.