# Документация Agentor

[Быстрый старт](quick-start.md) · [Настройка](configuration.md) · [Терминал и headless](terminal.md) · [Agentor Desktop](desktop.md)

## Работа с проектом

| Задача | Справочник |
|---|---|
| Поставить задачу и проверить результат | [Цели](goals.md) · [Условия завершения](completion-gate.md) |
| Продолжить работу или остановить процесс | [Сессии и восстановление](sessions.md) · [Фоновые задачи](tasks.md) |
| Распределить работу | [Профили](agent-profiles.md) · [Команды агентов](teams.md) · [Workflows](workflows.md) |
| Найти и изменить код | [Инструменты](tools.md) · [Индексация](indexing.md) · [История и откат](history.md) |
| Управлять доступом | [Разрешения и shell](permissions.md) · [Git и рабочие деревья](workspaces.md) |
| Подключить модель или инструменты | [Провайдеры](providers.md) · [MCP](mcp.md) · [Расширяемость](extensions.md) |
| Управлять данными | [Контекст](context.md) · [Компактизация](compaction.md) · [Память](memory.md) · [Хранилище](storage.md) |

## Устройство и диагностика

- Управление по распоряжениям (проект): [первые поставки и приёмка](environment-rollout.md) · [видимость и действия модели](environment-control.md) · [контракт настроек](settings-contract.md).

- Проект архитектуры: [как собирать harness](harness.md) · [план развития](agentor-os.md) · [среда пользователя](environment.md) · [хранилище](environment-storage.md) · [Application API](application-api.md).
- [Сценарии использования](vision.md), [дорожная карта LLM-ядра](roadmap.md) и [границы ядра](roadmap.md#границы-ядра-agentor).
- [Архитектура](architecture.md), [исполнение запросов](runtime.md) и [разделение runtime на крейты](runtime-decomposition.md): `agentor-session-store`, `agentor-executor`, `agentor-workspace-change`, `agentor-tools-host` и `agentor-team` выделены; клиенты работают через фасад `agentor_runtime`.
- [Диагностика](diagnostics.md), [проверки](testing.md) и [метрики](metrics.md).
- [Аудит расхода контекста](context-audit.md): открытые замечания по кэшу, компакции и размеру результатов инструментов.
