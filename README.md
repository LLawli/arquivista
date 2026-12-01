# arquivista

Para quem lê e-mail no Gmail e quer uma cópia própria, fora do Google, que
se atualiza sozinha: o arquivista mantém um **arquivo do Gmail em Maildir**,
atualizado em até um minuto, que qualquer cliente Maildir ou IMAP pode ler.
Ele só lê o Gmail (escopo `gmail.readonly`): não muda nada lá, e nunca apaga
nada do arquivo.

- **Incremental pela Gmail API.** Cada volta pergunta só o que mudou
  (`history.list`): parado, é uma chamada HTTP por minuto. A primeira volta
  baixa tudo; as outras, só o novo.
- **Uma cópia por mensagem.** Cada label do Gmail vira uma pasta de
  *hardlinks* para a cópia em `Todos/`, sem ocupar disco a mais. A INBOX
  aparece como `INBOX`, os enviados como `Enviados`, `contato/banco` como
  `contato/banco`.
- **Lida e com estrela viram as flags do Maildir** (`S` e `F`), e acompanham
  o Gmail.
- **Nada some.** Mensagem apagada no Gmail, ou na lixeira, continua em
  `Todos/` e ganha um link em `Apagados no Gmail/`. Spam, lixeira e rascunhos
  nunca são baixados.
- **Label apagada e recriada não quebra nada.** Cada mensagem é identificada
  pelo id do Gmail, que nunca muda. Esse é o caso que derruba o mbsync com
  `UIDVALIDITY genuinely changed`.
- **Prazo em todo pedido.** Uma resposta que trava vira falha em 2 min; a
  volta seguinte tenta de novo, esperando 1, 2, 5 e no máximo 15 min.
- **Dentro da cota da API.** No máximo 60 pedidos por minuto, espaçados.
  Se a cota estourar mesmo assim, a volta para no primeiro 403 (sem gastar
  mais cota), espera o minuto virar e continua de onde parou. A primeira
  volta de uma caixa de 3,3 mil mensagens leva cerca de 1 h; as seguintes,
  2 pedidos por minuto.
- **Métricas para o Prometheus**, num `.prom` para o textfile collector do
  node-exporter, e [regras de alerta](docs/alertas/) que só disparam com
  falha que dura.

Decisões e formato em disco: [docs/arquitetura.md](docs/arquitetura.md).

## Instalar

Em container. Cada versão publica uma imagem FROM scratch (~3 MB, só o
binário estático) para amd64 e arm64, e o binário em
[Releases](https://github.com/LLawli/arquivista/releases):

```sh
docker pull ghcr.io/llawli/arquivista:<versão>
```

Ou a imagem do código, pelo [Dockerfile](Dockerfile):

```sh
docker build --build-arg REVISAO=$(git rev-parse --short HEAD) -t arquivista:<rev> .
```

Ou o binário do código, com Rust 1.85+:

```sh
cargo install --locked --git https://github.com/LLawli/arquivista
```

## Credenciais do Google

1. No [Google Cloud](https://console.cloud.google.com/), num projeto com a
   **Gmail API** ligada, crie um cliente OAuth do tipo **Desktop app**
   (*Google Auth Platform → Clients*) e baixe o JSON. Um cliente que você já
   usa (o do carteiro, por exemplo) também serve: cada autorização tem o seu
   refresh token.
2. Em *Data access*, adicione o escopo
   `https://www.googleapis.com/auth/gmail.readonly`.
3. Em *Audience*, deixe o app **In production**. Em *Testing*, o refresh
   token vence em 7 dias.
4. Numa máquina com navegador:

   ```sh
   arquivista autorizar cliente.json arquivista.env
   ```

   Abra a URL, entre com a conta do Gmail a arquivar e aceite. O
   `arquivista.env` (0600) sai com `ARQUIVISTA_CLIENT_ID`,
   `ARQUIVISTA_CLIENT_SECRET` e `ARQUIVISTA_REFRESH_TOKEN`, pronto para o
   `env_file` do compose. O login em outro aparelho funciona como no carteiro:
   `--porta N` com `ssh -L`, ou `--escutar` e `--retorno` atrás de um proxy.

## Rodar

```yaml
services:
  arquivista:
    image: arquivista:<rev>
    user: "1000:1000"        # quem vai ler o arquivo
    read_only: true
    cap_drop: [ALL]
    security_opt: ["no-new-privileges:true"]
    env_file: arquivista.env
    environment:
      ARQUIVISTA_METRICAS: /metricas/arquivista.prom
    volumes:
      - ./dados:/dados
      - /var/lib/node-exporter:/metricas
    restart: unless-stopped
```

Configuração pelo ambiente (ver [.env.example](.env.example)):

| Variável | Padrão | |
|---|---|---|
| `ARQUIVISTA_CLIENT_ID`, `ARQUIVISTA_CLIENT_SECRET`, `ARQUIVISTA_REFRESH_TOKEN` | | obrigatórias, do `autorizar` |
| `ARQUIVISTA_DADOS` | `/dados` | `maildir/` e `estado/` ficam aqui |
| `ARQUIVISTA_INTERVALO_S` | `60` | entre uma volta bem-sucedida e a próxima |
| `ARQUIVISTA_PARALELO` | `4` | downloads ao mesmo tempo |
| `ARQUIVISTA_PEDIDOS_POR_MINUTO` | `60` | teto de pedidos à API, espaçados por igual (`0`: sem teto) |
| `ARQUIVISTA_TEMPO_PEDIDO_S` | `120` | prazo de cada pedido à API, corpo incluído |
| `ARQUIVISTA_METRICAS` | | arquivo `.prom`; vazio desliga |

Outros comandos:

```sh
arquivista uma-vez     # uma volta e sai (0 se deu certo)
arquivista estado      # resumo do arquivo em disco, sem rede
```

## Ler o arquivo

O arquivo é um Maildir com `LAYOUT=fs`, em `<dados>/maildir`. Montado
`:ro`, o cliente nunca muda nada.

- **Python:** `mailbox.Maildir("<dados>/maildir/INBOX")`.
- **notmuch / aerc / mutt:** apontar para `<dados>/maildir`.
- **IMAP com o Dovecot**, só leitura:

  ```
  mail_location = maildir:/mail:LAYOUT=fs:INBOX=/mail/INBOX:INDEX=/var/lib/dovecot/index/%u
  ```

  O índice fica fora do arquivo, que pode ficar montado `:ro`. As flags que o
  cliente mudar ficam só no índice do Dovecot.

## Desenvolver

`scripts/ci.sh` roda todos os gates, e o CI roda o mesmo script: fmt,
clippy sem warnings, os testes (unitários e de ponta a ponta contra um Gmail
falso), `cargo audit` e o promtool nas regras de alerta. Toda mudança de
comportamento visível entra em `## [Unreleased]` do
[CHANGELOG](CHANGELOG.md).

Release: `cargo set-version <versão>` (do cargo-edit), `## [Unreleased]`
vira `## [<versão>] - <AAAA-MM-DD>` com um `## [Unreleased]` vazio em cima,
commit e `git tag -a v<versão> -m v<versão>` e `git push origin v<versão>`.
O workflow `release` compila estático (musl) em x86_64 e aarch64, testa,
publica a imagem `ghcr.io/llawli/arquivista:<versão>` (e `latest`) com esses
mesmos binários e cria o release. No primeiro release, o pacote nasce privado
no GHCR: torne-o público em Packages, Package settings.

Licença [GPL-3.0-or-later](LICENSE).
