//! Uma volta de sincronização e o laço que as repete.
//!
//! - **Completa** (primeira vez, ou historyId expirado): lê o historyId do
//!   perfil **antes** de listar (o que mudar durante a volta aparece na
//!   próxima), lista as mensagens e os membros de cada label, baixa só o que
//!   falta e acerta labels, flags e apagadas de todas.
//! - **Incremental:** `history.list` desde o historyId salvo; para cada
//!   mensagem tocada, o estado atual dela (`format=minimal`) decide. Olhar o
//!   estado, e não reaplicar o histórico, deixa a volta idempotente: se cair
//!   no meio, o historyId não avança e a próxima refaz o mesmo trabalho.
//!
//! Spam, lixeira e rascunho nunca são baixados. O que já estava no arquivo e
//! vai para a lixeira (ou é apagado de vez) vai para `Apagados no Gmail`.

use crate::arquivo::{Arquivo, mapear_pastas};
use crate::gmail::{Credenciais, Falha, Gmail};
use crate::metricas::Metricas;
use futures_util::StreamExt;
use std::collections::{BTreeMap, BTreeSet};
use std::path::PathBuf;
use std::sync::Arc;
use std::sync::atomic::Ordering;
use std::time::{Duration, Instant};

/// Depois de estourar a cota por minuto da API: o minuto vira e a volta
/// seguinte continua de onde parou, sem a espera crescente das outras falhas
/// (que faria a primeira volta de uma caixa grande levar horas).
pub const ESPERA_COTA: Duration = Duration::from_secs(65);

/// Espera depois de cada falha seguida: 1, 2, 5 e no máximo 15 minutos.
pub const ESPERAS_FALHA: [Duration; 4] = [
    Duration::from_secs(60),
    Duration::from_secs(120),
    Duration::from_secs(300),
    Duration::from_secs(900),
];

#[derive(Debug, Clone)]
pub struct Config {
    pub dados: PathBuf,
    pub credenciais: Credenciais,
    pub intervalo: Duration,
    pub paralelo: usize,
    pub pagina: u32,
    /// Teto de pedidos à API por minuto, espaçados por igual (0: sem teto).
    pub pedidos_por_minuto: u32,
    pub metricas: Option<PathBuf>,
    /// Prazo de cada pedido à API, corpo incluído. Uma mensagem de 25 MB vem
    /// em ~34 MB de base64 dentro do JSON.
    pub tempo_pedido: Duration,
    pub api_gmail: String,
    pub api_token: String,
}

impl Config {
    /// Lê do ambiente (o `.env` do compose). Ver `.env.example`.
    pub fn do_ambiente() -> Result<Config, String> {
        Config::de(|k| std::env::var(k).ok())
    }

    pub fn de(var: impl Fn(&str) -> Option<String>) -> Result<Config, String> {
        let obrigatoria = |k: &str| {
            var(k)
                .filter(|v| !v.trim().is_empty())
                .ok_or_else(|| format!("falta {k} no ambiente"))
        };
        let numero = |k: &str, padrao: u64, min: u64, max: u64| -> Result<u64, String> {
            match var(k).filter(|v| !v.trim().is_empty()) {
                None => Ok(padrao),
                Some(v) => match v.trim().parse::<u64>() {
                    Ok(n) if (min..=max).contains(&n) => Ok(n),
                    _ => Err(format!("{k}={v}: use um número de {min} a {max}")),
                },
            }
        };
        Ok(Config {
            dados: PathBuf::from(var("ARQUIVISTA_DADOS").unwrap_or_else(|| "/dados".into())),
            credenciais: Credenciais {
                client_id: obrigatoria("ARQUIVISTA_CLIENT_ID")?,
                client_secret: obrigatoria("ARQUIVISTA_CLIENT_SECRET")?,
                refresh_token: obrigatoria("ARQUIVISTA_REFRESH_TOKEN")?,
            },
            intervalo: Duration::from_secs(numero("ARQUIVISTA_INTERVALO_S", 60, 10, 86_400)?),
            paralelo: numero("ARQUIVISTA_PARALELO", 4, 1, 16)? as usize,
            pagina: numero("ARQUIVISTA_PAGINA", 500, 1, 500)? as u32,
            pedidos_por_minuto: numero("ARQUIVISTA_PEDIDOS_POR_MINUTO", 60, 0, 6000)? as u32,
            tempo_pedido: Duration::from_secs(numero("ARQUIVISTA_TEMPO_PEDIDO_S", 120, 1, 3600)?),
            metricas: var("ARQUIVISTA_METRICAS")
                .filter(|v| !v.trim().is_empty())
                .map(PathBuf::from),
            api_gmail: var("ARQUIVISTA_API_GMAIL")
                .unwrap_or_else(|| crate::gmail::API_PADRAO.into()),
            api_token: var("ARQUIVISTA_API_TOKEN")
                .unwrap_or_else(|| crate::gmail::TOKEN_PADRAO.into()),
        })
    }
}

#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Resumo {
    pub completa: bool,
    pub tocadas: usize,
    pub baixadas: usize,
    pub apagadas: usize,
}

pub struct Sincronizador {
    gmail: Gmail,
    arquivo: Arquivo,
    paralelo: usize,
    pub metricas: Arc<Metricas>,
}

fn erro_disco(e: std::io::Error) -> Falha {
    Falha::Temporaria(format!("disco: {e}"))
}

/// Labels que nunca entram no arquivo.
fn fora_do_arquivo(m: &crate::gmail::Meta) -> bool {
    m.tem("SPAM") || m.tem("TRASH") || m.tem("DRAFT")
}

impl Sincronizador {
    pub fn new(config: &Config) -> Result<Sincronizador, String> {
        let arquivo = Arquivo::abrir(&config.dados, true)
            .map_err(|e| format!("{}: {e}", config.dados.display()))?;
        let gmail = Gmail::new(
            crate::gmail::http(config.tempo_pedido),
            &config.api_gmail,
            &config.api_token,
            config.credenciais.clone(),
            config.pagina,
            config.pedidos_por_minuto,
        );
        let s = Sincronizador {
            gmail,
            arquivo,
            paralelo: config.paralelo,
            metricas: Arc::new(Metricas::nova()),
        };
        s.atualizar_contagens();
        // O último sucesso sobrevive ao restart (fica no estado). Sem ele
        // (primeira vez), conta a partir de agora. Zero faria o alerta "sem
        // sincronizar" disparar logo depois de qualquer restart com o Gmail
        // fora do ar.
        s.metricas.ultimo_sucesso.store(
            s.arquivo
                .ultimo_sucesso()
                .unwrap_or_else(crate::arquivo::agora_unix),
            Ordering::Relaxed,
        );
        Ok(s)
    }

    pub fn arquivo(&self) -> &Arquivo {
        &self.arquivo
    }

    fn atualizar_contagens(&self) {
        let m = &self.metricas;
        m.mensagens
            .store(self.arquivo.quantas() as u64, Ordering::Relaxed);
        m.apagadas
            .store(self.arquivo.apagadas() as u64, Ordering::Relaxed);
        m.bytes.store(self.arquivo.bytes(), Ordering::Relaxed);
    }

    /// Uma volta, com as métricas de sucesso e falha.
    pub async fn ciclo(&mut self) -> Result<Resumo, Falha> {
        let inicio = Instant::now();
        let m = Arc::clone(&self.metricas);
        m.ciclos.fetch_add(1, Ordering::Relaxed);
        let r = self.volta().await;
        m.ultima_duracao_ms
            .store(inicio.elapsed().as_millis() as u64, Ordering::Relaxed);
        m.token_ok.store(self.gmail.token_ok(), Ordering::Relaxed);
        self.atualizar_contagens();
        match &r {
            Ok(_) => {
                m.ultimo_sucesso
                    .store(crate::arquivo::agora_unix(), Ordering::Relaxed);
                m.falhas_consecutivas.store(0, Ordering::Relaxed);
            }
            Err(_) => {
                m.falhas.fetch_add(1, Ordering::Relaxed);
                m.falhas_consecutivas.fetch_add(1, Ordering::Relaxed);
            }
        }
        r
    }

    async fn volta(&mut self) -> Result<Resumo, Falha> {
        // Labels criadas, renomeadas ou apagadas não aparecem no histórico:
        // a lista de labels vem em toda volta (1 unidade de cota).
        let labels = self.gmail.labels().await?;
        self.arquivo
            .remapear(mapear_pastas(&labels))
            .map_err(erro_disco)?;
        match self.arquivo.history_id().map(str::to_string) {
            None => self.completa().await,
            Some(h) => match self.incremental(&h).await {
                Err(Falha::NaoExiste) => {
                    crate::log::aviso("historico_expirado", &[("history_id", &h)]);
                    self.completa().await
                }
                r => r,
            },
        }
    }

    async fn completa(&mut self) -> Result<Resumo, Falha> {
        let h = self.gmail.history_id().await?;
        let mut todas = self.gmail.listar(None).await?;
        for rascunho in self.gmail.listar(Some("DRAFT")).await? {
            todas.remove(&rascunho);
        }
        // labels de cada mensagem, montadas pela lista de cada label: umas
        // poucas chamadas por label, e não uma por mensagem
        let mut labels_de: BTreeMap<String, Vec<String>> = BTreeMap::new();
        let consultar: Vec<String> = self
            .arquivo
            .pastas()
            .keys()
            .cloned()
            .chain(["UNREAD".to_string(), "STARRED".to_string()])
            .collect();
        for label in consultar {
            for id in self.gmail.listar(Some(&label)).await? {
                labels_de.entry(id).or_default().push(label.clone());
            }
        }
        let locais: BTreeSet<String> = self.arquivo.ids().cloned().collect();
        let faltando: Vec<String> = todas.difference(&locais).cloned().collect();
        let mut resumo = Resumo {
            completa: true,
            tocadas: todas.len(),
            ..Resumo::default()
        };
        resumo.baixadas = self.baixar(faltando).await?;
        let vazio = Vec::new();
        for id in todas.intersection(&locais) {
            let labels = labels_de.get(id).unwrap_or(&vazio);
            self.arquivo.atualizar(id, labels).map_err(erro_disco)?;
        }
        for id in locais.difference(&todas) {
            if !self.arquivo.mensagem(id).is_some_and(|m| m.apagada) {
                self.arquivo.marcar_apagada(id).map_err(erro_disco)?;
                resumo.apagadas += 1;
            }
        }
        self.arquivo.concluir(h).map_err(erro_disco)?;
        Ok(resumo)
    }

    async fn incremental(&mut self, desde: &str) -> Result<Resumo, Falha> {
        let (tocadas, novo) = self.gmail.historico(desde).await?;
        let mut resumo = Resumo {
            tocadas: tocadas.len(),
            ..Resumo::default()
        };
        let mut baixar = Vec::new();
        let mut falha: Option<Falha> = None;
        let gmail = &self.gmail;
        let mut estados = futures_util::stream::iter(tocadas)
            .map(|id| async move {
                let r = gmail.minima(&id).await;
                (id, r)
            })
            .buffer_unordered(self.paralelo);
        while let Some((id, r)) = estados.next().await {
            let local = self.arquivo.contem(&id);
            match r {
                Err(Falha::NaoExiste) => {
                    if local {
                        self.arquivo.marcar_apagada(&id).map_err(erro_disco)?;
                        resumo.apagadas += 1;
                    }
                }
                Err(e) => {
                    // Para no primeiro erro: com a cota estourada, todo pedido
                    // seguinte falharia também (e gastaria mais cota).
                    falha = Some(e);
                    break;
                }
                Ok(m) if fora_do_arquivo(&m) => {
                    if local && !self.arquivo.mensagem(&id).is_some_and(|x| x.apagada) {
                        self.arquivo.marcar_apagada(&id).map_err(erro_disco)?;
                        resumo.apagadas += 1;
                    }
                }
                Ok(m) if local => self
                    .arquivo
                    .atualizar(&id, &m.label_ids)
                    .map_err(erro_disco)?,
                Ok(_) => baixar.push(id),
            }
        }
        drop(estados);
        if let Some(e) = falha {
            // o historyId fica onde estava: a próxima volta refaz
            return Err(e);
        }
        resumo.baixadas = self.baixar(baixar).await?;
        self.arquivo.concluir(novo).map_err(erro_disco)?;
        Ok(resumo)
    }

    /// Baixa e grava, `paralelo` por vez. Uma mensagem que some no meio
    /// (404) é pulada. Qualquer outra falha para os downloads ali mesmo (os
    /// que estão em andamento são cancelados) e é devolvida: o que já foi
    /// gravado fica, e a próxima volta só baixa o resto.
    async fn baixar(&mut self, ids: Vec<String>) -> Result<usize, Falha> {
        let total = ids.len();
        if total > 0 {
            crate::log::info("baixando", &[("mensagens", &total.to_string())]);
        }
        let gmail = &self.gmail;
        let mut fluxo = futures_util::stream::iter(ids)
            .map(|id| async move {
                let r = gmail.bruta(&id).await;
                (id, r)
            })
            .buffer_unordered(self.paralelo);
        let mut baixadas = 0;
        let mut falha = None;
        while let Some((id, r)) = fluxo.next().await {
            match r {
                Ok((m, _)) if fora_do_arquivo(&m) => {}
                Ok((m, bruto)) => {
                    self.arquivo
                        .gravar(&id, m.internal_ms(), &bruto, &m.label_ids)
                        .map_err(erro_disco)?;
                    baixadas += 1;
                    self.metricas.baixadas.fetch_add(1, Ordering::Relaxed);
                    if baixadas % 500 == 0 {
                        crate::log::info(
                            "baixando",
                            &[
                                ("feitas", &baixadas.to_string()),
                                ("de", &total.to_string()),
                            ],
                        );
                        self.metricas
                            .mensagens
                            .store(self.arquivo.quantas() as u64, Ordering::Relaxed);
                    }
                }
                Err(Falha::NaoExiste) => {}
                Err(e) => {
                    crate::log::aviso(
                        "mensagem_sem_baixar",
                        &[("id", &id), ("erro", &e.to_string())],
                    );
                    falha = Some(e);
                    break;
                }
            }
        }
        match falha {
            Some(e) => Err(e),
            None => Ok(baixadas),
        }
    }
}

/// Espera depois de uma falha, a n-ésima seguida (n ≥ 1).
pub fn espera_depois(falha: &Falha, n: u64) -> Duration {
    match falha {
        Falha::Cota(_) => ESPERA_COTA,
        _ => espera_falha(n),
    }
}

/// Espera depois da n-ésima falha seguida (n ≥ 1).
pub fn espera_falha(n: u64) -> Duration {
    let i = (n.max(1) - 1).min(ESPERAS_FALHA.len() as u64 - 1) as usize;
    ESPERAS_FALHA[i]
}

#[cfg(test)]
mod testes {
    use super::*;
    use std::collections::HashMap;

    fn ambiente(pares: &[(&str, &str)]) -> impl Fn(&str) -> Option<String> {
        let m: HashMap<String, String> = pares
            .iter()
            .map(|(k, v)| (k.to_string(), v.to_string()))
            .collect();
        move |k| m.get(k).cloned()
    }

    const CRED: [(&str, &str); 3] = [
        ("ARQUIVISTA_CLIENT_ID", "id"),
        ("ARQUIVISTA_CLIENT_SECRET", "segredo"),
        ("ARQUIVISTA_REFRESH_TOKEN", "refresh"),
    ];

    #[test]
    fn config_com_padroes() {
        let c = Config::de(ambiente(&CRED)).unwrap();
        assert_eq!(c.dados, PathBuf::from("/dados"));
        assert_eq!(c.intervalo, Duration::from_secs(60));
        assert_eq!(c.paralelo, 4);
        assert_eq!(c.pagina, 500);
        assert_eq!(c.pedidos_por_minuto, 60);
        assert_eq!(c.metricas, None);
        assert_eq!(c.tempo_pedido, Duration::from_secs(120));
        assert_eq!(c.api_gmail, "https://gmail.googleapis.com");
    }

    #[test]
    fn config_recusa_faltas_e_numeros_fora() {
        assert!(
            Config::de(ambiente(&CRED[..2]))
                .unwrap_err()
                .contains("ARQUIVISTA_REFRESH_TOKEN")
        );
        let mut v = CRED.to_vec();
        v.push(("ARQUIVISTA_CLIENT_ID", " "));
        assert!(Config::de(ambiente(&v)).is_err());
        for (k, val) in [
            ("ARQUIVISTA_INTERVALO_S", "5"),
            ("ARQUIVISTA_PARALELO", "0"),
            ("ARQUIVISTA_PARALELO", "x"),
            ("ARQUIVISTA_PAGINA", "501"),
        ] {
            let mut v = CRED.to_vec();
            v.push((k, val));
            assert!(Config::de(ambiente(&v)).is_err(), "{k}={val}");
        }
        let mut v = CRED.to_vec();
        v.push(("ARQUIVISTA_METRICAS", "/m/arquivista.prom"));
        v.push(("ARQUIVISTA_INTERVALO_S", "30"));
        let c = Config::de(ambiente(&v)).unwrap();
        assert_eq!(c.metricas, Some(PathBuf::from("/m/arquivista.prom")));
        assert_eq!(c.intervalo, Duration::from_secs(30));
    }

    #[test]
    fn cota_espera_o_minuto_virar_sem_crescer() {
        for n in [1, 3, 20] {
            assert_eq!(espera_depois(&Falha::Cota("x".into()), n), ESPERA_COTA);
        }
        assert_eq!(
            espera_depois(&Falha::Temporaria("x".into()), 4),
            Duration::from_secs(900)
        );
    }

    #[test]
    fn esperas_crescem_ate_o_teto() {
        let s = |n| espera_falha(n).as_secs();
        assert_eq!(
            (s(0), s(1), s(2), s(3), s(4), s(50)),
            (60, 60, 120, 300, 900, 900)
        );
    }
}
