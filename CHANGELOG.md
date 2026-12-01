# Changelog

Formato [Keep a Changelog](https://keepachangelog.com/pt-BR/1.1.0/).

## [Unreleased]

### Adicionado

- Arquivo do Gmail em Maildir (`LAYOUT=fs`) pela Gmail API, só leitura:
  volta completa na primeira vez e incremental pelo `history.list` depois, a
  cada 60 s.
- Uma cópia por mensagem em `Todos/`; INBOX, enviados e cada label do
  usuário como pastas de hardlinks. Flags `S` e `F` pelas labels UNREAD e
  STARRED.
- Mensagem apagada no Gmail (ou na lixeira) fica no arquivo, com link em
  `Apagados no Gmail/`. Spam, lixeira e rascunhos não são baixados.
- `arquivista autorizar`: OAuth com PKCE, escopo `gmail.readonly`, grava o
  `.env` do container.
- `arquivista uma-vez` e `arquivista estado`.
- Métricas num `.prom` para o textfile collector do node-exporter e regras de
  alerta testadas com promtool (`docs/alertas/`).
- Dockerfile multi-stage, usuário não-root.
- Ritmo de pedidos à API (`ARQUIVISTA_PEDIDOS_POR_MINUTO`, 60 por padrão),
  para a volta completa caber na cota por minuto do Gmail. Cota estourada
  mesmo assim: espera 65 s e continua, sem a espera crescente das outras
  falhas.

### Corrigido

- Um erro no meio dos downloads (a cota da API estourada, por exemplo) para
  a volta ali mesmo, em vez de seguir pedindo todas as mensagens restantes.
  Erros da API aparecem no log pelo `message` do Google, com `(cota)` quando
  é o limite de uso.
