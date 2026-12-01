# Alertas

PromQL em [regras.yml](regras.yml), testada com
`promtool test rules testes.yml` (o `scripts/ci.sh` roda, pelo container
`prom/prometheus` se não houver promtool). Cada expressão devolve um valor
positivo quando há problema e nada quando está tudo bem: no Grafana,
condição `A > 0` e "sem dados" = OK.

O arquivista depende do Gmail, e uma volta que falha (rede, 5xx, 429) é
normal: ele tenta de novo sozinho. Nenhuma regra olha falha isolada.

## Arquivo sem sincronizar

Nenhuma volta deu certo nas últimas 6 h. O Gmail continua recebendo
normalmente; o que atrasa é a cópia.

```sh
docker logs --since 6h arquivista 2>&1 | grep evento=falhou | tail
```

O campo `erro=` diz o motivo:

- `rede: ...`: DNS ou saída para a internet do container.
- `HTTP 429` ou `HTTP 403 ... rateLimitExceeded`: cota da API. Passa sozinho.
- `HTTP 5xx`: o Google. Passa sozinho.
- `disco: ...`: o volume de dados (cheio, somente leitura, permissão).
- `token recusado`: ver abaixo.

Uma mensagem que falha sempre (`evento=mensagem_sem_baixar id=...`) segura o
historyId: confira a mensagem no Gmail pelo id.

## Arquivista parado

O `arquivista.prom` não é regravado há 15 min (ele o regrava a cada 30 s),
ou sumiu.

```sh
docker ps -a --filter name=arquivista
docker logs --tail 50 arquivista
```

`evento=fatal` diz o motivo (variável faltando, volume sem permissão). Com o
container de pé, o problema é o diretório de métricas: o arquivista precisa
escrever nele (`evento=metricas_sem_gravar`), e o node-exporter precisa
lê-lo.

## Token recusado

O Google recusou o refresh token por mais de 1 h (`invalid_grant`). Isso
acontece com o acesso do app revogado, a senha da conta trocada, ou o app
voltando para *Testing*, onde o token vale 7 dias. Não se resolve sozinho.

1. Confira em *Google Auth Platform → Audience* que o app está **In
   production**.
2. Rode `arquivista autorizar cliente.json arquivista.env` de novo (ver o
   README, *Credenciais do Google*).
3. Troque o `.env` do container e recrie-o. A próxima volta retoma de onde
   parou; se o historyId tiver vencido, faz uma volta completa sem baixar o
   que já está no disco.
