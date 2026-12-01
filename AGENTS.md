# Instruções para agentes

Arquivo do Gmail em Maildir pela Gmail API, só leitura. Leia o README (o quê
e como usar) e `docs/arquitetura.md` (por quê e formato em disco) antes de
mudar algo.

- **Gates:** `scripts/ci.sh`. Rode antes de dar algo por pronto.
- **CHANGELOG:** toda mudança de comportamento visível entra em
  `## [Unreleased]` no mesmo commit.
- **Invariantes:** nunca escrever no Gmail (escopo só `gmail.readonly`);
  nunca apagar nada de `Todos/`; só mexer em arquivos com o nome do
  arquivista (`*.arquivista:2,*`); o historyId só avança no fim de uma volta
  sem erro; nada do corpo das mensagens nem segredo no log.
- **Testes:** casos novos de sincronização vão em `tests/ponta_a_ponta.rs`,
  contra o Gmail falso de lá; regras de alerta novas, com teste em
  `docs/alertas/testes.yml`.
