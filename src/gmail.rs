//! Cliente da Gmail API, só leitura (escopo `gmail.readonly`): perfil,
//! labels, lista de mensagens, mensagem crua e histórico. O token de acesso é
//! renovado sozinho pelo refresh token.

use crate::arquivo::Label;
use base64::Engine;
use base64::engine::general_purpose::{GeneralPurpose, GeneralPurposeConfig};
use base64::engine::{DecodePaddingMode, general_purpose};
use reqwest::{Client, StatusCode};
use serde::Deserialize;
use serde::de::DeserializeOwned;
use std::collections::BTreeSet;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::Duration;
use tokio::sync::Mutex;
use tokio::time::Instant;

pub const ESCOPO: &str = "https://www.googleapis.com/auth/gmail.readonly";
pub const API_PADRAO: &str = "https://gmail.googleapis.com";
pub const TOKEN_PADRAO: &str = "https://oauth2.googleapis.com/token";
const TEMPO_CONEXAO: Duration = Duration::from_secs(10);
const MARGEM_TOKEN: Duration = Duration::from_secs(60);

/// O `raw` do Gmail é base64url; com ou sem `=` no fim, conforme a mensagem.
const BASE64URL: GeneralPurpose = GeneralPurpose::new(
    &base64::alphabet::URL_SAFE,
    GeneralPurposeConfig::new().with_decode_padding_mode(DecodePaddingMode::Indifferent),
);

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Falha {
    /// Rede, 5xx, token: a próxima volta tenta de novo.
    Temporaria(String),
    /// 429, ou 403 de cota: o limite por minuto da API acabou. Passa sozinho
    /// quando o minuto vira.
    Cota(String),
    /// 404: a mensagem não existe mais, ou o historyId é velho demais.
    NaoExiste,
}

impl std::fmt::Display for Falha {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Falha::Temporaria(m) | Falha::Cota(m) => f.write_str(m),
            Falha::NaoExiste => f.write_str("HTTP 404"),
        }
    }
}

#[derive(Clone)]
pub struct Credenciais {
    pub client_id: String,
    pub client_secret: String,
    pub refresh_token: String,
}

impl std::fmt::Debug for Credenciais {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Credenciais")
            .field("client_id", &self.client_id)
            .finish_non_exhaustive()
    }
}

/// Cliente HTTP com rustls (ring) e as raízes da Mozilla embutidas: a imagem
/// não precisa do repositório de certificados do sistema. `tempo_pedido` vale
/// para o pedido inteiro, corpo incluído: nenhuma volta fica presa.
pub fn http(tempo_pedido: Duration) -> Client {
    let raizes = tokio_rustls::rustls::RootCertStore {
        roots: webpki_roots::TLS_SERVER_ROOTS.to_vec(),
    };
    let tls = tokio_rustls::rustls::ClientConfig::builder_with_provider(Arc::new(
        tokio_rustls::rustls::crypto::ring::default_provider(),
    ))
    .with_safe_default_protocol_versions()
    .expect("versões de TLS do ring")
    .with_root_certificates(raizes)
    .with_no_client_auth();
    Client::builder()
        .tls_backend_preconfigured(tls)
        .connect_timeout(TEMPO_CONEXAO)
        .timeout(tempo_pedido)
        .pool_idle_timeout(Duration::from_secs(90))
        .user_agent(concat!("arquivista/", env!("CARGO_PKG_VERSION")))
        .build()
        .expect("cliente HTTP")
}

/// O que interessa de uma mensagem (`format=minimal` ou `format=raw`).
#[derive(Debug, Clone, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct Meta {
    pub id: String,
    #[serde(default)]
    pub label_ids: Vec<String>,
    /// milissegundos desde a época, como texto
    #[serde(default)]
    pub internal_date: Option<String>,
    #[serde(default)]
    raw: Option<String>,
}

impl Meta {
    pub fn internal_ms(&self) -> u64 {
        self.internal_date
            .as_deref()
            .and_then(|d| d.parse().ok())
            .unwrap_or(0)
    }

    pub fn tem(&self, label: &str) -> bool {
        self.label_ids.iter().any(|l| l == label)
    }
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct Perfil {
    history_id: String,
}

#[derive(Deserialize)]
struct ListaLabels {
    #[serde(default)]
    labels: Vec<Label>,
}

#[derive(Deserialize)]
struct Ref {
    id: String,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct PaginaMensagens {
    #[serde(default)]
    messages: Vec<Ref>,
    next_page_token: Option<String>,
}

#[derive(Deserialize)]
struct Envolta {
    message: Ref,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct Registro {
    #[serde(default)]
    messages: Vec<Ref>,
    #[serde(default)]
    messages_added: Vec<Envolta>,
    #[serde(default)]
    messages_deleted: Vec<Envolta>,
    #[serde(default)]
    labels_added: Vec<Envolta>,
    #[serde(default)]
    labels_removed: Vec<Envolta>,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct PaginaHistorico {
    #[serde(default)]
    history: Vec<Registro>,
    next_page_token: Option<String>,
    history_id: Option<String>,
}

#[derive(Deserialize)]
struct RespostaToken {
    access_token: String,
    expires_in: u64,
}

pub struct Gmail {
    http: Client,
    api: String,
    token_url: String,
    credenciais: Credenciais,
    pagina: u32,
    /// Espaço mínimo entre o início de dois pedidos à API (zero: sem ritmo).
    espaco: Duration,
    proximo: Mutex<Instant>,
    acesso: Mutex<Option<(String, Instant)>>,
    token_ok: AtomicBool,
}

/// [`Falha::Cota`] ou [`Falha::Temporaria`], com o texto de [`resumo_erro`].
pub fn falha_http(status: StatusCode, corpo: &str) -> Falha {
    let texto = resumo_erro(status, corpo);
    if texto.contains(" (cota): ") {
        Falha::Cota(texto)
    } else {
        Falha::Temporaria(texto)
    }
}

/// `HTTP 403 (cota): <message do Google>`. O corpo de erro da API é JSON
/// (`{"error": {"message": ...}}`); só o `message` vai para o log.
pub fn resumo_erro(status: StatusCode, corpo: &str) -> String {
    let mensagem = serde_json::from_str::<serde_json::Value>(corpo)
        .ok()
        .and_then(|v| v["error"]["message"].as_str().map(str::to_string))
        .unwrap_or_else(|| corpo.to_string());
    let cota = status == StatusCode::TOO_MANY_REQUESTS
        || (status == StatusCode::FORBIDDEN
            && (mensagem.contains("Quota exceeded") || mensagem.contains("Rate Limit")));
    format!(
        "HTTP {}{}: {}",
        status.as_u16(),
        if cota { " (cota)" } else { "" },
        mensagem
            .chars()
            .take(300)
            .collect::<String>()
            .replace(['\n', '\r'], " ")
    )
}

fn erro_rede(e: reqwest::Error) -> Falha {
    Falha::Temporaria(format!("rede: {e}"))
}

fn codificar(s: &str) -> String {
    crate::autorizar::codificar(s)
}

impl Gmail {
    pub fn new(
        http: Client,
        api: &str,
        token_url: &str,
        credenciais: Credenciais,
        pagina: u32,
        pedidos_por_minuto: u32,
    ) -> Gmail {
        Gmail {
            http,
            api: api.trim_end_matches('/').to_string(),
            token_url: token_url.to_string(),
            credenciais,
            pagina: pagina.clamp(1, 500),
            espaco: if pedidos_por_minuto == 0 {
                Duration::ZERO
            } else {
                Duration::from_secs(60) / pedidos_por_minuto
            },
            proximo: Mutex::new(Instant::now()),
            acesso: Mutex::new(None),
            token_ok: AtomicBool::new(true),
        }
    }

    /// Falso depois de o Google recusar o refresh token (revogado, expirado):
    /// nada mais sincroniza até alguém rodar `arquivista autorizar` de novo.
    pub fn token_ok(&self) -> bool {
        self.token_ok.load(Ordering::Relaxed)
    }

    async fn token(&self) -> Result<String, Falha> {
        let mut acesso = self.acesso.lock().await;
        if let Some((t, validade)) = acesso.as_ref()
            && Instant::now() < *validade
        {
            return Ok(t.clone());
        }
        let c = &self.credenciais;
        let r = self
            .http
            .post(&self.token_url)
            .form(&[
                ("client_id", c.client_id.as_str()),
                ("client_secret", c.client_secret.as_str()),
                ("refresh_token", c.refresh_token.as_str()),
                ("grant_type", "refresh_token"),
            ])
            .send()
            .await
            .map_err(erro_rede)?;
        let status = r.status();
        let corpo = r.text().await.map_err(erro_rede)?;
        if !status.is_success() {
            if corpo.contains("invalid_grant") {
                self.token_ok.store(false, Ordering::Relaxed);
                return Err(Falha::Temporaria(
                    "token recusado (invalid_grant): rode `arquivista autorizar` de novo".into(),
                ));
            }
            return Err(Falha::Temporaria(format!(
                "token: HTTP {}",
                status.as_u16()
            )));
        }
        let t: RespostaToken = serde_json::from_str(&corpo)
            .map_err(|e| Falha::Temporaria(format!("token ilegível: {e}")))?;
        self.token_ok.store(true, Ordering::Relaxed);
        let validade =
            Instant::now() + Duration::from_secs(t.expires_in).saturating_sub(MARGEM_TOKEN);
        *acesso = Some((t.access_token.clone(), validade));
        Ok(t.access_token)
    }

    /// GET em `/gmail/v1/users/me/<caminho>`; um 401 renova o token e tenta
    /// uma vez mais.
    /// Espera a vez deste pedido: no máximo `pedidos_por_minuto`, espaçados
    /// por igual. A cota da Gmail API é por usuário e por minuto; passar dela
    /// dá 403/429 em tudo até o minuto virar.
    async fn esperar_vez(&self) {
        if self.espaco.is_zero() {
            return;
        }
        let alvo = {
            let mut p = self.proximo.lock().await;
            let alvo = (*p).max(Instant::now());
            *p = alvo + self.espaco;
            alvo
        };
        tokio::time::sleep_until(alvo).await;
    }

    async fn get<T: DeserializeOwned>(&self, caminho: &str) -> Result<T, Falha> {
        let url = format!("{}/gmail/v1/users/me/{caminho}", self.api);
        let mut renovou = false;
        loop {
            let token = self.token().await?;
            self.esperar_vez().await;
            let r = self
                .http
                .get(&url)
                .bearer_auth(&token)
                .send()
                .await
                .map_err(erro_rede)?;
            let status = r.status();
            if status == StatusCode::UNAUTHORIZED && !renovou {
                renovou = true;
                *self.acesso.lock().await = None;
                continue;
            }
            if status == StatusCode::NOT_FOUND {
                return Err(Falha::NaoExiste);
            }
            if !status.is_success() {
                let corpo = r.text().await.unwrap_or_default();
                return Err(falha_http(status, &corpo));
            }
            return r
                .json()
                .await
                .map_err(|e| Falha::Temporaria(format!("resposta ilegível: {e}")));
        }
    }

    /// O historyId atual da caixa.
    pub async fn history_id(&self) -> Result<String, Falha> {
        Ok(self.get::<Perfil>("profile").await?.history_id)
    }

    pub async fn labels(&self) -> Result<Vec<Label>, Falha> {
        Ok(self.get::<ListaLabels>("labels").await?.labels)
    }

    /// Ids de todas as mensagens (fora spam e lixeira), ou só das que têm a
    /// label, página a página.
    pub async fn listar(&self, label: Option<&str>) -> Result<BTreeSet<String>, Falha> {
        let mut ids = BTreeSet::new();
        let mut pagina: Option<String> = None;
        loop {
            let mut q = format!("messages?maxResults={}", self.pagina);
            if let Some(l) = label {
                q.push_str(&format!("&labelIds={}", codificar(l)));
            }
            if let Some(p) = &pagina {
                q.push_str(&format!("&pageToken={}", codificar(p)));
            }
            let p: PaginaMensagens = self.get(&q).await?;
            ids.extend(p.messages.into_iter().map(|m| m.id));
            match p.next_page_token {
                Some(t) if !t.is_empty() => pagina = Some(t),
                _ => return Ok(ids),
            }
        }
    }

    pub async fn minima(&self, id: &str) -> Result<Meta, Falha> {
        self.get(&format!("messages/{}?format=minimal", codificar(id)))
            .await
    }

    /// A mensagem inteira (RFC 822), já decodificada, e as labels dela.
    pub async fn bruta(&self, id: &str) -> Result<(Meta, Vec<u8>), Falha> {
        let mut m: Meta = self
            .get(&format!("messages/{}?format=raw", codificar(id)))
            .await?;
        let raw = m
            .raw
            .take()
            .ok_or_else(|| Falha::Temporaria(format!("mensagem {id} sem raw")))?;
        let bruto = BASE64URL
            .decode(raw.as_bytes())
            .or_else(|_| general_purpose::STANDARD.decode(raw.as_bytes()))
            .map_err(|e| Falha::Temporaria(format!("mensagem {id}: base64: {e}")))?;
        Ok((m, bruto))
    }

    /// Ids das mensagens que mudaram desde `desde` e o historyId novo.
    /// [`Falha::NaoExiste`] quer dizer historyId velho demais: sincronização
    /// completa.
    pub async fn historico(&self, desde: &str) -> Result<(BTreeSet<String>, String), Falha> {
        let mut ids = BTreeSet::new();
        let mut novo = desde.to_string();
        let mut pagina: Option<String> = None;
        loop {
            let mut q = format!(
                "history?startHistoryId={}&maxResults={}",
                codificar(desde),
                self.pagina
            );
            if let Some(p) = &pagina {
                q.push_str(&format!("&pageToken={}", codificar(p)));
            }
            let p: PaginaHistorico = self.get(&q).await?;
            for r in p.history {
                ids.extend(r.messages.into_iter().map(|m| m.id));
                for e in r
                    .messages_added
                    .into_iter()
                    .chain(r.messages_deleted)
                    .chain(r.labels_added)
                    .chain(r.labels_removed)
                {
                    ids.insert(e.message.id);
                }
            }
            if let Some(h) = p.history_id {
                novo = h;
            }
            match p.next_page_token {
                Some(t) if !t.is_empty() => pagina = Some(t),
                _ => return Ok((ids, novo)),
            }
        }
    }
}

#[cfg(test)]
mod testes {
    use super::*;

    #[test]
    fn base64url_com_e_sem_padding() {
        assert_eq!(BASE64URL.decode("aGk").unwrap(), b"hi");
        assert_eq!(BASE64URL.decode("aGk=").unwrap(), b"hi");
        assert_eq!(BASE64URL.decode("-_8").unwrap(), [0xfb, 0xff]);
    }

    #[test]
    fn meta_do_json_do_gmail() {
        let m: Meta = serde_json::from_str(
            r#"{"id":"18c","threadId":"18c","labelIds":["INBOX","UNREAD"],"internalDate":"1700000000123","historyId":"9","sizeEstimate":10}"#,
        )
        .unwrap();
        assert_eq!(m.internal_ms(), 1_700_000_000_123);
        assert!(m.tem("UNREAD"));
        assert!(!m.tem("STARRED"));
    }

    #[test]
    fn erros_da_api_resumidos() {
        let cota = r#"{"error":{"code":403,"message":"Quota exceeded for quota metric 'Total Query Cost' and limit 'Units per minute per user'","status":"PERMISSION_DENIED"}}"#;
        assert_eq!(
            resumo_erro(StatusCode::FORBIDDEN, cota),
            "HTTP 403 (cota): Quota exceeded for quota metric 'Total Query Cost' and limit 'Units per minute per user'"
        );
        assert!(resumo_erro(StatusCode::TOO_MANY_REQUESTS, "x").starts_with("HTTP 429 (cota): x"));
        assert!(matches!(
            falha_http(StatusCode::FORBIDDEN, cota),
            Falha::Cota(_)
        ));
        assert!(matches!(
            falha_http(StatusCode::TOO_MANY_REQUESTS, ""),
            Falha::Cota(_)
        ));
        assert!(matches!(
            falha_http(StatusCode::FORBIDDEN, "{}"),
            Falha::Temporaria(_)
        ));
        assert!(matches!(
            falha_http(StatusCode::INTERNAL_SERVER_ERROR, ""),
            Falha::Temporaria(_)
        ));
        assert_eq!(
            resumo_erro(
                StatusCode::FORBIDDEN,
                r#"{"error":{"message":"Insufficient Permission"}}"#
            ),
            "HTTP 403: Insufficient Permission"
        );
        assert_eq!(
            resumo_erro(StatusCode::BAD_GATEWAY, "<html>\nerro</html>"),
            "HTTP 502: <html> erro</html>"
        );
    }

    #[test]
    fn credenciais_nao_vazam_no_debug() {
        let c = Credenciais {
            client_id: "id".into(),
            client_secret: "segredo".into(),
            refresh_token: "refresh".into(),
        };
        let d = format!("{c:?}");
        assert!(!d.contains("segredo") && !d.contains("refresh"), "{d}");
    }
}
