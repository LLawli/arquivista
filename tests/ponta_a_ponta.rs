//! Ponta a ponta: o sincronizador fala com um Gmail falso (axum) que guarda
//! mensagens, labels e histórico como o de verdade, e o resultado é conferido
//! no disco.

use arquivista::gmail::Credenciais;
use arquivista::sincronizar::{Config, Sincronizador};
use axum::extract::{Path as Caminho, Query, State};
use axum::http::{HeaderMap, StatusCode};
use axum::response::{IntoResponse, Response};
use axum::routing::{get, post};
use axum::{Json, Router};
use base64::Engine;
use serde_json::{Value, json};
use std::collections::{BTreeMap, BTreeSet, HashMap};
use std::fs;
use std::net::SocketAddr;
use std::os::unix::fs::MetadataExt;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};
use std::time::Duration;

// ---------------------------------------------------------------- mock

#[derive(Clone)]
struct Msg {
    raw: Vec<u8>,
    labels: BTreeSet<String>,
    internal_ms: u64,
}

#[derive(Default)]
struct Caixa {
    msgs: BTreeMap<String, Msg>,
    /// (id, nome, tipo)
    labels: Vec<(String, String, String)>,
    /// (historyId do registro, mensagem tocada)
    historico: Vec<(u64, String)>,
    hid: u64,
    /// historyId mais antigo que ainda responde; abaixo disso, 404
    hid_minimo: u64,
    falhar_raw: BTreeSet<String>,
    falhar_minimal: BTreeSet<String>,
    /// downloads (`format=raw`) que ainda cabem na cota; `None`: sem limite.
    /// Esgotada, todo pedido responde 403 de cota, como o Gmail.
    cota_raw: Option<u32>,
    atraso: Duration,
    token_recusado: bool,
    pedidos: HashMap<&'static str, u32>,
}

type Mock = Arc<Mutex<Caixa>>;

const SISTEMA: [&str; 8] = [
    "INBOX",
    "SENT",
    "UNREAD",
    "STARRED",
    "SPAM",
    "TRASH",
    "DRAFT",
    "IMPORTANT",
];

impl Caixa {
    fn nova() -> Caixa {
        let mut c = Caixa {
            hid: 100,
            ..Caixa::default()
        };
        for l in SISTEMA {
            c.labels.push((l.into(), l.into(), "system".into()));
        }
        c
    }

    fn tocar(&mut self, id: &str) {
        self.hid += 1;
        self.historico.push((self.hid, id.to_string()));
    }

    fn label(&mut self, id: &str, nome: &str) {
        self.labels.push((id.into(), nome.into(), "user".into()));
    }

    fn chegar(&mut self, id: &str, labels: &[&str]) {
        let n = self.msgs.len() as u64;
        self.msgs.insert(
            id.into(),
            Msg {
                raw: format!("Message-ID: <{id}@x>\r\nSubject: {id}\r\n\r\ncorpo {id}\r\n")
                    .into_bytes(),
                labels: labels.iter().map(|s| s.to_string()).collect(),
                internal_ms: 1_700_000_000_000 + n * 1000,
            },
        );
        self.tocar(id);
    }

    fn rotular(&mut self, id: &str, por: &[&str], tirar: &[&str]) {
        let m = self.msgs.get_mut(id).unwrap();
        for l in por {
            m.labels.insert(l.to_string());
        }
        for l in tirar {
            m.labels.remove(*l);
        }
        self.tocar(id);
    }

    fn apagar_de_vez(&mut self, id: &str) {
        self.msgs.remove(id);
        self.tocar(id);
    }

    /// Apaga a label e a tira das mensagens, sem histórico por mensagem.
    fn apagar_label(&mut self, id: &str) {
        self.labels.retain(|(l, _, _)| l != id);
        for m in self.msgs.values_mut() {
            m.labels.remove(id);
        }
    }

    fn contar(&mut self, k: &'static str) {
        *self.pedidos.entry(k).or_default() += 1;
    }
}

fn autorizado(h: &HeaderMap) -> bool {
    h.get("authorization").and_then(|v| v.to_str().ok()) == Some("Bearer tok")
}

fn nao_autorizado() -> Response {
    (StatusCode::UNAUTHORIZED, "{}").into_response()
}

async fn token(State(m): State<Mock>) -> Response {
    let recusado = {
        let mut c = m.lock().unwrap();
        c.contar("token");
        c.token_recusado
    };
    if recusado {
        return (StatusCode::BAD_REQUEST, r#"{"error":"invalid_grant"}"#).into_response();
    }
    Json(json!({"access_token": "tok", "expires_in": 3600})).into_response()
}

async fn atrasar(m: &Mock) {
    let a = m.lock().unwrap().atraso;
    if !a.is_zero() {
        tokio::time::sleep(a).await;
    }
}

async fn perfil(State(m): State<Mock>, h: HeaderMap) -> Response {
    if !autorizado(&h) {
        return nao_autorizado();
    }
    let mut c = m.lock().unwrap();
    c.contar("perfil");
    Json(json!({"emailAddress": "a@b", "historyId": c.hid.to_string()})).into_response()
}

async fn labels(State(m): State<Mock>, h: HeaderMap) -> Response {
    if !autorizado(&h) {
        return nao_autorizado();
    }
    atrasar(&m).await;
    let mut c = m.lock().unwrap();
    c.contar("labels");
    let l: Vec<Value> = c
        .labels
        .iter()
        .map(|(id, n, t)| json!({"id": id, "name": n, "type": t}))
        .collect();
    Json(json!({ "labels": l })).into_response()
}

fn pagina<T: Clone>(itens: &[T], q: &HashMap<String, String>) -> (Vec<T>, Option<String>) {
    let tam: usize = q
        .get("maxResults")
        .and_then(|v| v.parse().ok())
        .unwrap_or(100);
    let inicio: usize = q.get("pageToken").and_then(|v| v.parse().ok()).unwrap_or(0);
    let fim = (inicio + tam).min(itens.len());
    let prox = (fim < itens.len()).then(|| fim.to_string());
    (itens[inicio.min(fim)..fim].to_vec(), prox)
}

async fn mensagens(
    State(m): State<Mock>,
    h: HeaderMap,
    Query(q): Query<HashMap<String, String>>,
) -> Response {
    if !autorizado(&h) {
        return nao_autorizado();
    }
    let mut c = m.lock().unwrap();
    c.contar("list");
    let ids: Vec<String> = c
        .msgs
        .iter()
        .filter(|(_, m)| match q.get("labelIds") {
            Some(l) => m.labels.contains(l),
            None => !m.labels.contains("SPAM") && !m.labels.contains("TRASH"),
        })
        .map(|(id, _)| id.clone())
        .collect();
    let (p, prox) = pagina(&ids, &q);
    let lista: Vec<Value> = p
        .iter()
        .map(|id| json!({"id": id, "threadId": id}))
        .collect();
    let mut r = json!({ "messages": lista, "resultSizeEstimate": ids.len() });
    if let Some(t) = prox {
        r["nextPageToken"] = json!(t);
    }
    Json(r).into_response()
}

async fn mensagem(
    State(m): State<Mock>,
    h: HeaderMap,
    Caminho(id): Caminho<String>,
    Query(q): Query<HashMap<String, String>>,
) -> Response {
    if !autorizado(&h) {
        return nao_autorizado();
    }
    let crua = q.get("format").map(String::as_str) == Some("raw");
    if crua {
        atrasar(&m).await;
    }
    let mut c = m.lock().unwrap();
    c.contar(if crua { "raw" } else { "minimal" });
    if crua {
        match c.cota_raw {
            Some(0) => {
                return (
                    StatusCode::FORBIDDEN,
                    r#"{"error":{"code":403,"message":"Quota exceeded for quota metric 'Total Query Cost' and limit 'Units per minute per user'","status":"PERMISSION_DENIED"}}"#,
                )
                    .into_response();
            }
            Some(n) => c.cota_raw = Some(n - 1),
            None => {}
        }
    }
    if (crua && c.falhar_raw.contains(&id)) || (!crua && c.falhar_minimal.contains(&id)) {
        return (StatusCode::INTERNAL_SERVER_ERROR, "{}").into_response();
    }
    let Some(msg) = c.msgs.get(&id) else {
        return (StatusCode::NOT_FOUND, "{}").into_response();
    };
    let mut r = json!({
        "id": id,
        "threadId": id,
        "labelIds": msg.labels.iter().collect::<Vec<_>>(),
        "internalDate": msg.internal_ms.to_string(),
        "historyId": c.hid.to_string(),
    });
    if crua {
        r["raw"] = json!(base64::engine::general_purpose::URL_SAFE_NO_PAD.encode(&msg.raw));
    }
    Json(r).into_response()
}

async fn historico(
    State(m): State<Mock>,
    h: HeaderMap,
    Query(q): Query<HashMap<String, String>>,
) -> Response {
    if !autorizado(&h) {
        return nao_autorizado();
    }
    let mut c = m.lock().unwrap();
    c.contar("history");
    let desde: u64 = q["startHistoryId"].parse().unwrap();
    if desde < c.hid_minimo {
        return (StatusCode::NOT_FOUND, "{}").into_response();
    }
    let registros: Vec<(u64, String)> = c
        .historico
        .iter()
        .filter(|(h, _)| *h > desde)
        .cloned()
        .collect();
    let (p, prox) = pagina(&registros, &q);
    let lista: Vec<Value> = p
        .iter()
        .map(|(h, id)| json!({"id": h.to_string(), "messages": [{"id": id, "threadId": id}]}))
        .collect();
    let mut r = json!({ "history": lista, "historyId": c.hid.to_string() });
    if let Some(t) = prox {
        r["nextPageToken"] = json!(t);
    }
    Json(r).into_response()
}

async fn subir(caixa: Caixa) -> (Mock, SocketAddr) {
    let m: Mock = Arc::new(Mutex::new(caixa));
    let app = Router::new()
        .route("/token", post(token))
        .route("/gmail/v1/users/me/profile", get(perfil))
        .route("/gmail/v1/users/me/labels", get(labels))
        .route("/gmail/v1/users/me/messages", get(mensagens))
        .route("/gmail/v1/users/me/messages/{id}", get(mensagem))
        .route("/gmail/v1/users/me/history", get(historico))
        .with_state(m.clone());
    let l = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let end = l.local_addr().unwrap();
    tokio::spawn(async move { axum::serve(l, app).await.unwrap() });
    (m, end)
}

// ---------------------------------------------------------------- apoio

struct DirTemp(PathBuf);

impl DirTemp {
    fn novo(nome: &str) -> DirTemp {
        let p = std::env::temp_dir().join(format!("arquivista-pap-{}-{nome}", std::process::id()));
        let _ = fs::remove_dir_all(&p);
        fs::create_dir_all(&p).unwrap();
        DirTemp(p)
    }
}

impl Drop for DirTemp {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.0);
    }
}

fn config(d: &DirTemp, end: SocketAddr) -> Config {
    Config {
        dados: d.0.clone(),
        credenciais: Credenciais {
            client_id: "id".into(),
            client_secret: "segredo".into(),
            refresh_token: "refresh".into(),
        },
        intervalo: Duration::from_secs(60),
        paralelo: 3,
        // páginas pequenas para exercitar a paginação
        pagina: 2,
        pedidos_por_minuto: 0,
        metricas: None,
        tempo_pedido: Duration::from_secs(10),
        api_gmail: format!("http://{end}"),
        api_token: format!("http://{end}/token"),
    }
}

fn em(d: &DirTemp, pasta: &str) -> Vec<String> {
    let mut v: Vec<String> = match fs::read_dir(d.0.join("maildir").join(pasta).join("cur")) {
        Ok(it) => it
            .map(|e| e.unwrap().file_name().to_string_lossy().to_string())
            .collect(),
        Err(_) => Vec::new(),
    };
    v.sort();
    v
}

fn ids_em(d: &DirTemp, pasta: &str) -> Vec<String> {
    em(d, pasta)
        .iter()
        .map(|n| n.split('.').nth(1).unwrap().to_string())
        .collect()
}

fn pedidos(m: &Mock, k: &str) -> u32 {
    m.lock().unwrap().pedidos.get(k).copied().unwrap_or(0)
}

fn caixa_inicial() -> Caixa {
    let mut c = Caixa::nova();
    c.label("Label_1", "contato");
    c.label("Label_2", "contato/japones");
    c.label("Label_3", "Financeiro");
    c.chegar("a1", &["INBOX", "UNREAD"]);
    c.chegar("a2", &["INBOX", "Label_1", "Label_2", "STARRED"]);
    c.chegar("a3", &["SENT"]);
    c.chegar("a4", &["Label_3"]);
    c.chegar("a5", &["INBOX", "Label_1", "IMPORTANT"]);
    c.chegar("sp", &["SPAM", "UNREAD"]);
    c.chegar("lx", &["TRASH"]);
    c.chegar("rs", &["DRAFT"]);
    c
}

fn nome(d: &DirTemp, id: &str) -> String {
    em(d, "Todos")
        .into_iter()
        .find(|n| n.split('.').nth(1) == Some(id))
        .unwrap_or_else(|| panic!("{id} não está em Todos"))
}

// ---------------------------------------------------------------- testes

#[tokio::test(flavor = "multi_thread")]
async fn completa_baixa_uma_vez_e_monta_as_pastas() {
    let d = DirTemp::novo("completa");
    let (m, end) = subir(caixa_inicial()).await;
    let mut s = Sincronizador::new(&config(&d, end)).unwrap();
    let r = s.ciclo().await.unwrap();
    assert!(r.completa);
    assert_eq!(r.baixadas, 5, "sem spam, lixeira e rascunho");
    assert_eq!(ids_em(&d, "Todos"), ["a1", "a2", "a3", "a4", "a5"]);
    assert_eq!(ids_em(&d, "INBOX"), ["a1", "a2", "a5"]);
    assert_eq!(ids_em(&d, "Enviados"), ["a3"]);
    assert_eq!(ids_em(&d, "contato"), ["a2", "a5"]);
    assert_eq!(ids_em(&d, "contato/japones"), ["a2"]);
    assert_eq!(ids_em(&d, "Financeiro"), ["a4"]);
    assert!(!d.0.join("maildir/IMPORTANT").exists());
    // flags: a1 não lida, a2 com estrela e lida
    assert!(nome(&d, "a1").ends_with(":2,"));
    assert!(nome(&d, "a2").ends_with(":2,FS"));
    // uma cópia só: INBOX, contato e contato/japones são links de Todos
    let a2 = fs::metadata(d.0.join("maildir/Todos/cur").join(nome(&d, "a2"))).unwrap();
    assert_eq!(a2.nlink(), 4);
    assert_eq!(
        fs::read(d.0.join("maildir/INBOX/cur").join(nome(&d, "a1"))).unwrap(),
        b"Message-ID: <a1@x>\r\nSubject: a1\r\n\r\ncorpo a1\r\n"
    );
    assert_eq!(s.arquivo().history_id(), Some("108"));
    assert_eq!(pedidos(&m, "raw"), 5);

    // nada mudou: uma chamada de histórico, nenhum download
    let r = s.ciclo().await.unwrap();
    assert!(!r.completa);
    assert_eq!(r.tocadas, 0);
    assert_eq!(pedidos(&m, "raw"), 5);
    assert_eq!(pedidos(&m, "history"), 1);
    let t = s.metricas.texto();
    assert!(t.contains("arquivista_mensagens 5\n"), "{t}");
    assert!(t.contains("arquivista_falhas_consecutivas 0\n"), "{t}");
}

#[tokio::test(flavor = "multi_thread")]
async fn incremental_traz_novas_labels_e_flags() {
    let d = DirTemp::novo("incremental");
    let (m, end) = subir(caixa_inicial()).await;
    let mut s = Sincronizador::new(&config(&d, end)).unwrap();
    s.ciclo().await.unwrap();
    {
        let mut c = m.lock().unwrap();
        c.chegar("b1", &["INBOX", "UNREAD", "Label_2"]);
        c.chegar("b2", &["INBOX", "UNREAD"]);
        c.rotular("a1", &["STARRED"], &["UNREAD"]);
        c.rotular("a5", &[], &["INBOX", "Label_1"]);
        c.rotular("b2", &["SPAM"], &["INBOX"]);
    }
    let r = s.ciclo().await.unwrap();
    assert!(!r.completa);
    assert_eq!(r.baixadas, 1, "b2 virou spam antes de ser baixada");
    assert_eq!(ids_em(&d, "Todos"), ["a1", "a2", "a3", "a4", "a5", "b1"]);
    assert_eq!(ids_em(&d, "INBOX"), ["a1", "a2", "b1"]);
    assert_eq!(ids_em(&d, "contato"), ["a2"]);
    assert_eq!(ids_em(&d, "contato/japones"), ["a2", "b1"]);
    assert!(nome(&d, "a1").ends_with(":2,FS"));
    assert!(
        em(&d, "INBOX").contains(&nome(&d, "a1")),
        "o link foi renomeado junto"
    );
    assert_eq!(pedidos(&m, "raw"), 6);
}

#[tokio::test(flavor = "multi_thread")]
async fn apagada_no_gmail_continua_no_arquivo() {
    let d = DirTemp::novo("apagada");
    let (m, end) = subir(caixa_inicial()).await;
    let mut s = Sincronizador::new(&config(&d, end)).unwrap();
    s.ciclo().await.unwrap();
    {
        let mut c = m.lock().unwrap();
        c.apagar_de_vez("a2");
        c.rotular("a4", &["TRASH"], &["Label_3"]);
    }
    let r = s.ciclo().await.unwrap();
    assert_eq!(r.apagadas, 2);
    assert_eq!(ids_em(&d, "Todos").len(), 5, "nada sai de Todos");
    assert_eq!(ids_em(&d, "Apagados no Gmail"), ["a2", "a4"]);
    assert_eq!(ids_em(&d, "INBOX"), ["a1", "a5"]);
    assert!(ids_em(&d, "contato/japones").is_empty());
    assert!(ids_em(&d, "Financeiro").is_empty());
    // a4 volta da lixeira
    m.lock().unwrap().rotular("a4", &["Label_3"], &["TRASH"]);
    s.ciclo().await.unwrap();
    assert_eq!(ids_em(&d, "Apagados no Gmail"), ["a2"]);
    assert_eq!(ids_em(&d, "Financeiro"), ["a4"]);
}

/// O caso que quebrou o mbsync em 27/11/2026: a label apagada e criada de novo
/// (outro id) no Gmail.
#[tokio::test(flavor = "multi_thread")]
async fn label_recriada_e_renomeada_nao_quebra() {
    let d = DirTemp::novo("label");
    let (m, end) = subir(caixa_inicial()).await;
    let mut s = Sincronizador::new(&config(&d, end)).unwrap();
    s.ciclo().await.unwrap();
    {
        let mut c = m.lock().unwrap();
        c.apagar_label("Label_2");
        c.label("Label_9", "contato/japones");
        c.rotular("a2", &["Label_9"], &[]);
        c.rotular("a1", &["Label_9"], &[]);
        // renomear não gera histórico nas mensagens
        c.labels.iter_mut().find(|l| l.0 == "Label_3").unwrap().1 = "Finanças/2026".into();
    }
    s.ciclo().await.unwrap();
    assert_eq!(ids_em(&d, "contato/japones"), ["a1", "a2"]);
    assert_eq!(ids_em(&d, "Finanças/2026"), ["a4"]);
    assert!(!d.0.join("maildir/Financeiro").exists());
    assert_eq!(ids_em(&d, "Todos").len(), 5);
}

#[tokio::test(flavor = "multi_thread")]
async fn historico_expirado_refaz_completa_sem_baixar_de_novo() {
    let d = DirTemp::novo("expirado");
    let (m, end) = subir(caixa_inicial()).await;
    let mut s = Sincronizador::new(&config(&d, end)).unwrap();
    s.ciclo().await.unwrap();
    {
        let mut c = m.lock().unwrap();
        c.chegar("c1", &["INBOX"]);
        c.rotular("a3", &["Label_3"], &[]);
        c.apagar_de_vez("a5");
        c.hid_minimo = c.hid;
    }
    let r = s.ciclo().await.unwrap();
    assert!(r.completa);
    assert_eq!(r.baixadas, 1);
    assert_eq!(pedidos(&m, "raw"), 6, "só a c1");
    assert_eq!(ids_em(&d, "Financeiro"), ["a3", "a4"]);
    assert_eq!(ids_em(&d, "Apagados no Gmail"), ["a5"]);
    assert_eq!(
        s.arquivo().history_id(),
        Some(m.lock().unwrap().hid.to_string().as_str())
    );
}

#[tokio::test(flavor = "multi_thread")]
async fn falha_no_meio_nao_avanca_o_historico() {
    let d = DirTemp::novo("falha");
    let (m, end) = subir(caixa_inicial()).await;
    // um por vez: d1 antes de d2, sem cancelar nada em andamento
    let mut cfg = config(&d, end);
    cfg.paralelo = 1;
    let mut s = Sincronizador::new(&cfg).unwrap();
    s.ciclo().await.unwrap();
    let antes = s.arquivo().history_id().unwrap().to_string();
    {
        let mut c = m.lock().unwrap();
        c.chegar("d1", &["INBOX"]);
        c.chegar("d2", &["INBOX"]);
        c.falhar_raw.insert("d2".into());
    }
    assert!(s.ciclo().await.is_err());
    assert_eq!(s.arquivo().history_id(), Some(antes.as_str()));
    assert_eq!(
        ids_em(&d, "INBOX"),
        ["a1", "a2", "a5", "d1"],
        "o que deu certo fica"
    );
    assert!(
        s.metricas
            .texto()
            .contains("arquivista_falhas_consecutivas 1\n")
    );

    // falha ao consultar o estado de uma mensagem conhecida: idem
    {
        let mut c = m.lock().unwrap();
        c.falhar_raw.clear();
        c.rotular("a3", &["STARRED"], &[]);
        c.falhar_minimal.insert("a3".into());
    }
    assert!(s.ciclo().await.is_err());
    assert_eq!(s.arquivo().history_id(), Some(antes.as_str()));
    assert!(nome(&d, "a3").ends_with(":2,S"));

    m.lock().unwrap().falhar_minimal.clear();
    // e reabrir do disco (como depois de um restart) continua de onde parou
    drop(s);
    let mut s = Sincronizador::new(&cfg).unwrap();
    s.ciclo().await.unwrap();
    assert_eq!(ids_em(&d, "INBOX"), ["a1", "a2", "a5", "d1", "d2"]);
    assert!(nome(&d, "a3").ends_with(":2,FS"));
    // 5 + d1 + d2 (falhou) + d2 (na volta seguinte); nada baixado duas vezes
    assert_eq!(pedidos(&m, "raw"), 8);
}

#[tokio::test(flavor = "multi_thread")]
async fn resposta_que_trava_vira_falha_no_prazo() {
    let d = DirTemp::novo("trava");
    let mut c = caixa_inicial();
    c.atraso = Duration::from_secs(30);
    let (_m, end) = subir(c).await;
    let mut cfg = config(&d, end);
    cfg.tempo_pedido = Duration::from_secs(1);
    let mut s = Sincronizador::new(&cfg).unwrap();
    let inicio = std::time::Instant::now();
    let e = s.ciclo().await.unwrap_err();
    assert!(
        inicio.elapsed() < Duration::from_secs(5),
        "{:?}",
        inicio.elapsed()
    );
    assert!(e.to_string().contains("rede"), "{e}");
}

#[tokio::test(flavor = "multi_thread")]
async fn token_recusado_aparece_nas_metricas() {
    let d = DirTemp::novo("token");
    let mut c = caixa_inicial();
    c.token_recusado = true;
    let (_m, end) = subir(c).await;
    let mut s = Sincronizador::new(&config(&d, end)).unwrap();
    let e = s.ciclo().await.unwrap_err();
    assert!(e.to_string().contains("invalid_grant"), "{e}");
    assert!(s.metricas.texto().contains("arquivista_token_ok 0\n"));
}

#[tokio::test(flavor = "multi_thread")]
async fn muitas_mensagens_em_paralelo() {
    let d = DirTemp::novo("muitas");
    let mut c = Caixa::nova();
    c.label("Label_1", "contato");
    for i in 0..300 {
        let l: &[&str] = if i % 3 == 0 {
            &["INBOX", "Label_1"]
        } else {
            &["INBOX", "UNREAD"]
        };
        c.chegar(&format!("m{i:03}"), l);
    }
    let (m, end) = subir(c).await;
    let mut cfg = config(&d, end);
    cfg.pagina = 50;
    cfg.paralelo = 8;
    let mut s = Sincronizador::new(&cfg).unwrap();
    let r = s.ciclo().await.unwrap();
    assert_eq!(r.baixadas, 300);
    assert_eq!(em(&d, "Todos").len(), 300);
    assert_eq!(em(&d, "INBOX").len(), 300);
    assert_eq!(em(&d, "contato").len(), 100);
    assert_eq!(pedidos(&m, "raw"), 300);
    assert!(
        fs::read_dir(d.0.join("maildir/Todos/tmp"))
            .unwrap()
            .next()
            .is_none()
    );
    let _ = Path::new("");
}

/// A cota da API acaba no meio da volta completa: os downloads param ali (sem
/// martelar a API com pedidos que vão falhar), o que veio fica, e a volta
/// seguinte baixa só o resto. Em 01/12/2026 a primeira versão seguiu pedindo
/// as 3 mil mensagens restantes, todas com 403.
#[tokio::test(flavor = "multi_thread")]
async fn cota_estourada_para_os_downloads() {
    let d = DirTemp::novo("cota");
    let mut c = Caixa::nova();
    for i in 0..60 {
        c.chegar(&format!("q{i:02}"), &["INBOX"]);
    }
    c.cota_raw = Some(10);
    let (m, end) = subir(c).await;
    let mut cfg = config(&d, end);
    cfg.paralelo = 4;
    cfg.pagina = 100;
    let mut s = Sincronizador::new(&cfg).unwrap();
    let e = s.ciclo().await.unwrap_err();
    assert!(matches!(e, arquivista::gmail::Falha::Cota(_)), "{e}");
    let pedidos_raw = pedidos(&m, "raw");
    assert!(
        pedidos_raw <= 10 + 4,
        "{pedidos_raw} pedidos: parou no primeiro 403 (mais os {} em andamento)",
        4
    );
    let gravadas = em(&d, "Todos").len();
    assert!((7..=10).contains(&gravadas), "{gravadas}");
    assert_eq!(
        s.arquivo().history_id(),
        None,
        "a volta completa não terminou"
    );

    m.lock().unwrap().cota_raw = None;
    let r = s.ciclo().await.unwrap();
    assert!(r.completa);
    assert_eq!(r.baixadas, 60 - gravadas);
    assert_eq!(em(&d, "Todos").len(), 60);
}

#[tokio::test(flavor = "multi_thread")]
async fn ritmo_espaca_os_pedidos() {
    let d = DirTemp::novo("ritmo");
    let mut c = Caixa::nova();
    for i in 0..8 {
        c.chegar(&format!("r{i}"), &["INBOX"]);
    }
    let (m, end) = subir(c).await;
    let mut cfg = config(&d, end);
    cfg.pagina = 100;
    cfg.paralelo = 8;
    // 600 por minuto: um a cada 100 ms, mesmo com 8 em paralelo
    cfg.pedidos_por_minuto = 600;
    let mut s = Sincronizador::new(&cfg).unwrap();
    let inicio = std::time::Instant::now();
    s.ciclo().await.unwrap();
    let passou = inicio.elapsed();
    let total: u32 = m
        .lock()
        .unwrap()
        .pedidos
        .iter()
        .filter(|(k, _)| **k != "token")
        .map(|(_, n)| n)
        .sum();
    assert!(total >= 14, "{total}");
    let minimo = Duration::from_millis(100) * (total - 1);
    assert!(
        passou >= minimo,
        "{total} pedidos em {passou:?}, mínimo {minimo:?}"
    );
    assert!(passou < minimo + Duration::from_secs(2), "{passou:?}");
}
