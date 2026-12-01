# Arquitetura

## Por que não o mbsync

O arquivista substituiu um mbsync (IMAP, senha de app) que rodava de hora
em hora. Medido em 01/12/2026 numa caixa de 3.372 mensagens:

- **Labels viram pastas IMAP.** Uma mensagem com três labels desce três
  vezes, mais uma em "Todos os e-mails": 7.461 arquivos e 434 MiB para 190
  MiB de mensagens únicas. Cada pasta é uma sessão de SELECT e listagem de
  UIDs a cada sync.
- **Label recriada quebra o sync.** Apagar uma label e criar de novo com o
  mesmo nome muda o UIDVALIDITY da pasta, e o mbsync para com `UIDVALIDITY
  genuinely changed` até alguém mexer à mão. Ficou 4 dias parado assim, sem
  backup.
- **Sem prazo.** Um sync ficou 26 h preso numa conexão.
- **Latência de até 1 h**, mais 20 a 140 s por sync.

A Gmail API resolve os três: a mensagem tem um id que nunca muda, as labels
são atributo (não pasta), e o `history.list` diz só o que mudou.

## Volta de sincronização

`src/sincronizar.rs`. Toda volta começa pelo `labels.list`, porque criar,
renomear e apagar labels não aparece no histórico. Depois:

- **Completa** (sem historyId salvo, ou historyId velho demais, que dá 404):
  1. `profile` dá o historyId **antes** de listar: o que mudar durante a
     volta aparece na próxima.
  2. `messages.list` (sem spam e lixeira), menos os rascunhos.
  3. `messages.list?labelIds=X` para cada label que é pasta, mais UNREAD e
     STARRED. São umas poucas chamadas por label, contra uma por mensagem.
  4. Baixa só o que não está no disco (`format=raw`, `paralelo` por vez).
  5. Acerta labels e flags de todas, e marca como apagadas as que sumiram.
- **Incremental:** `history.list` desde o historyId salvo dá os ids tocados.
  Para cada um, o estado atual (`format=minimal`) decide: 404 ou
  spam/lixeira é apagada; conhecida é atualizada; nova é baixada.

Olhar o estado atual, em vez de reaplicar os registros do histórico, deixa a
volta idempotente. O historyId só avança no fim de uma volta sem erro: se
algo falha no meio, a próxima refaz o mesmo trabalho, e o que já foi gravado
não é baixado de novo.

## Em disco

`src/arquivo.rs`, em `<dados>/maildir`:

```
Todos/cur/1700000000.18c2f0a1b2.arquivista:2,S    a única cópia
INBOX/cur/1700000000.18c2f0a1b2.arquivista:2,S    hardlink
contato/japones/cur/...                           hardlink (label contato/japones)
Enviados/  Apagados no Gmail/  <labels do usuário>/
```

- O nome é `<internalDate em s>.<id do Gmail>.arquivista:2,<flags>`. O id no
  nome é a chave: reabrir o arquivo reconstrói tudo pelo disco, que é a
  verdade.
- A gravação é `Todos/tmp`, fsync, rename para `Todos/cur` e fsync do
  diretório. A data de modificação é a `internalDate` do Gmail, que o Dovecot
  usa como INTERNALDATE.
- **Nada sai de `Todos`.** Labels tiradas, apagadas ou renomeadas mexem só nos
  links. Diretórios saem só vazios (`remove_dir`).
- O nome de cada label é limpo para não escapar da raiz (`..`), não virar
  pasta oculta (`.x`) e não cair em cima de `cur`, `new` e `tmp`. Uma label
  do usuário chamada `INBOX`, `Todos`, `Enviados` ou `Apagados no Gmail` vira
  `<nome> (label)`.
- `<dados>/estado/estado.json` guarda o historyId, a hora do último sucesso e
  o mapa label → pasta (para achar a pasta velha de uma label renomeada).
- Arquivos que não são do arquivista (um `.mbsyncstate`, um índice do
  Dovecot) ficam onde estão, intocados.

Entre dois `await` do sincronizador, memória e disco estão sempre de acordo:
os métodos do `Arquivo` não esperam. Parar o processo no meio de uma volta é
seguro.

## Cota da API

A Gmail API tem cota por usuário e por minuto ("Units per minute per user",
métrica "Total Query Cost"), e neste projeto do Google ela é bem mais baixa
que os 15 mil por minuto da documentação. Medido em 01/12/2026:

- sem ritmo, 282 downloads em 9 s e o primeiro 403; a versão de então seguiu
  pedindo as outras 3 mil mensagens, todas com 403;
- a 240 por minuto (com a cota ainda gasta pelos 403), 152 pedidos e outro
  403.

Por isso:

- todo pedido passa por um ritmo (`ARQUIVISTA_PEDIDOS_POR_MINUTO`, 60 por
  padrão, espaçados por igual, valendo para os `paralelo` juntos);
- o primeiro erro para a volta ali mesmo: os downloads em andamento são
  cancelados, o que já foi gravado fica;
- 429 e 403 de cota são `Falha::Cota`: a próxima volta vem em 65 s, sem a
  espera crescente das outras falhas.

## Falhas e métricas

Toda falha é temporária para o laço: espera 1, 2, 5 e no máximo 15 min e
tenta de novo. Uma volta que falha não alerta; as
[regras](alertas/regras.yml) olham a falha que dura (6 h sem sucesso,
processo parado, token recusado por 1 h). O `.prom` é regravado a cada 30 s,
mesmo no meio de uma volta longa, e a data dele é o sinal de vida.
