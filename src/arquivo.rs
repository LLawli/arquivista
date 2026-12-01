//! O arquivo em disco: um Maildir com `LAYOUT=fs` (uma pasta por caixa, as
//! subcaixas como subdiretórios), o formato que o Dovecot, o notmuch, o mutt e
//! o `mailbox.Maildir` do Python leem.
//!
//! - `Todos/cur/` guarda a única cópia de cada mensagem, em
//!   `<segundos>.<id do Gmail>.arquivista:2,<flags>`. Nada sai daqui, nunca:
//!   o arquivo só cresce.
//! - Cada label (e a INBOX, e os enviados) é uma pasta com **hardlinks** para
//!   o arquivo de `Todos`: zero cópia em disco. Tirar uma mensagem de uma
//!   label apaga só o link.
//! - `Apagados no Gmail/` tem links para o que saiu do Gmail (apagado de vez
//!   ou na lixeira): a cópia continua em `Todos`.
//! - As flags do Maildir acompanham o Gmail: `S` (lida) sem a label UNREAD,
//!   `F` (com estrela) com STARRED. Mudou, o arquivo é renomeado em todas as
//!   pastas.
//!
//! O estado em memória é reconstruído do disco ao abrir (o disco é a verdade);
//! `estado/estado.json` guarda só o historyId e o mapa label → pasta.
//! Nenhum método aqui espera (`await`): entre dois pontos de espera do
//! sincronizador, memória e disco estão sempre de acordo.

use serde::{Deserialize, Serialize};
use std::collections::{BTreeMap, BTreeSet, HashMap};
use std::fs::{self, File, OpenOptions};
use std::io::{self, Write};
use std::os::unix::fs::{DirBuilderExt, OpenOptionsExt};
use std::path::{Path, PathBuf};
use std::time::{Duration, SystemTime, UNIX_EPOCH};

pub const TODOS: &str = "Todos";
pub const APAGADOS: &str = "Apagados no Gmail";
pub const INBOX: &str = "INBOX";
pub const ENVIADOS: &str = "Enviados";
/// Nomes de pasta que uma label do usuário não pode tomar.
const RESERVADOS: [&str; 4] = [TODOS, APAGADOS, INBOX, ENVIADOS];
const SUFIXO: &str = ".arquivista";
const MODO_ARQUIVO: u32 = 0o640;
const MODO_DIR: u32 = 0o750;

/// Uma label do Gmail como `labels.list` a devolve.
#[derive(Debug, Clone, PartialEq, Eq, Deserialize)]
pub struct Label {
    pub id: String,
    pub name: String,
    #[serde(default, rename = "type")]
    pub tipo: String,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Mensagem {
    /// `<segundos>.<id>.arquivista`, sem o `:2,<flags>`.
    pub base: String,
    pub flags: String,
    /// Ids das labels que viram pasta (as de [`Arquivo::pastas`]).
    pub labels: BTreeSet<String>,
    pub apagada: bool,
    pub tamanho: u64,
}

impl Mensagem {
    pub fn nome(&self) -> String {
        nome_arquivo(&self.base, &self.flags)
    }
}

#[derive(Debug, Default, Serialize, Deserialize)]
struct Estado {
    history_id: Option<String>,
    /// segundos desde a época do fim da última volta que deu certo
    #[serde(default)]
    ultimo_sucesso: Option<u64>,
    /// id da label → caminho da pasta, relativo à raiz do Maildir
    pastas: BTreeMap<String, String>,
}

pub struct Arquivo {
    raiz: PathBuf,
    arquivo_estado: PathBuf,
    history_id: Option<String>,
    ultimo_sucesso: Option<u64>,
    pastas: BTreeMap<String, String>,
    msgs: HashMap<String, Mensagem>,
}

pub fn nome_arquivo(base: &str, flags: &str) -> String {
    format!("{base}:2,{flags}")
}

pub fn base_de(id: &str, internal_ms: u64) -> String {
    format!("{}.{id}{SUFIXO}", internal_ms / 1000)
}

/// `(id, base, flags)` de um nome gravado pelo arquivista; `None` para
/// qualquer outro arquivo (que fica onde está, intocado).
pub fn ler_nome(nome: &str) -> Option<(String, String, String)> {
    let (base, flags) = nome.split_once(":2,")?;
    let sem_sufixo = base.strip_suffix(SUFIXO)?;
    let (segundos, id) = sem_sufixo.split_once('.')?;
    let valido = |s: &str, f: fn(char) -> bool| !s.is_empty() && s.chars().all(f);
    if !valido(segundos, |c| c.is_ascii_digit())
        || !valido(id, |c| c.is_ascii_alphanumeric())
        || !flags.chars().all(|c| c.is_ascii_uppercase())
    {
        return None;
    }
    Some((id.to_string(), base.to_string(), flags.to_string()))
}

/// Flags do Maildir (em ordem alfabética, como a especificação pede) a partir
/// das labels do Gmail.
pub fn flags_de(labels_gmail: &[String]) -> String {
    let tem = |l: &str| labels_gmail.iter().any(|x| x == l);
    let mut f = String::new();
    if tem("STARRED") {
        f.push('F');
    }
    if !tem("UNREAD") {
        f.push('S');
    }
    f
}

/// O caminho da pasta de uma label do usuário. `/` é hierarquia; cada parte
/// é limpa para não sair da raiz, não esconder a pasta (`.x`) e não cair em
/// cima dos `cur`, `new` e `tmp` do Maildir.
pub fn caminho_label(nome: &str) -> String {
    let partes: Vec<String> = nome
        .split('/')
        .map(|p| {
            let mut s: String = p
                .trim()
                .chars()
                .map(|c| if c.is_control() { '_' } else { c })
                .collect();
            if s.is_empty() {
                s.push('_');
            }
            if s.starts_with('.') {
                s.replace_range(0..1, "_");
            }
            if matches!(s.as_str(), "cur" | "new" | "tmp") {
                s.push('_');
            }
            s
        })
        .collect();
    let mut caminho = partes.join("/");
    let primeira = partes[0].as_str();
    if RESERVADOS.iter().any(|r| r.eq_ignore_ascii_case(primeira)) {
        caminho.replace_range(0..primeira.len(), &format!("{primeira} (label)"));
    }
    caminho
}

/// Label → pasta, para as labels que viram pasta: INBOX, SENT e as do
/// usuário. CATEGORY_*, IMPORTANT, UNREAD, STARRED etc. ficam de fora (as
/// duas últimas viram flags). Dois nomes que dariam a mesma pasta ganham
/// ` (2)`, ` (3)`..., na ordem dos ids.
pub fn mapear_pastas(labels: &[Label]) -> BTreeMap<String, String> {
    let mut ordenadas: Vec<&Label> = labels.iter().collect();
    ordenadas.sort_by(|a, b| a.id.cmp(&b.id));
    let mut usadas: BTreeSet<String> = BTreeSet::new();
    let mut mapa = BTreeMap::new();
    for l in ordenadas {
        let base = match (l.id.as_str(), l.tipo.as_str()) {
            ("INBOX", _) => INBOX.to_string(),
            ("SENT", _) => ENVIADOS.to_string(),
            (_, "user") => caminho_label(&l.name),
            _ => continue,
        };
        let mut caminho = base.clone();
        let mut n = 2;
        while usadas.contains(&caminho) {
            caminho = format!("{base} ({n})");
            n += 1;
        }
        usadas.insert(caminho.clone());
        mapa.insert(l.id.clone(), caminho);
    }
    mapa
}

fn criar_dir(p: &Path) -> io::Result<()> {
    fs::DirBuilder::new()
        .recursive(true)
        .mode(MODO_DIR)
        .create(p)
}

fn criar_maildir(p: &Path) -> io::Result<()> {
    for sub in ["cur", "new", "tmp"] {
        criar_dir(&p.join(sub))?;
    }
    Ok(())
}

fn sincronizar_dir(p: &Path) -> io::Result<()> {
    File::open(p)?.sync_all()
}

fn ignorar_inexistente(r: io::Result<()>) -> io::Result<()> {
    match r {
        Err(e) if e.kind() == io::ErrorKind::NotFound => Ok(()),
        r => r,
    }
}

fn ignorar_existente(r: io::Result<()>) -> io::Result<()> {
    match r {
        Err(e) if e.kind() == io::ErrorKind::AlreadyExists => Ok(()),
        r => r,
    }
}

/// Nomes dos arquivos de `<pasta>/cur` (pasta que não existe: nenhum).
fn listar_cur(pasta: &Path) -> io::Result<Vec<String>> {
    let mut nomes = Vec::new();
    match fs::read_dir(pasta.join("cur")) {
        Ok(it) => {
            for e in it {
                if let Some(n) = e?.file_name().to_str() {
                    nomes.push(n.to_string());
                }
            }
        }
        Err(e) if e.kind() == io::ErrorKind::NotFound => {}
        Err(e) => return Err(e),
    }
    Ok(nomes)
}

impl Arquivo {
    /// Abre (e cria, se preciso) o arquivo em `dados/maildir` e o estado em
    /// `dados/estado`. Com `reparar`, limpa o `Todos/tmp` (gravação que um
    /// crash interrompeu) e acerta links com flags velhas (crash entre renomear
    /// em `Todos` e nas pastas). Sem, só lê: é o `arquivista estado`.
    pub fn abrir(dados: &Path, reparar: bool) -> io::Result<Arquivo> {
        let raiz = dados.join("maildir");
        let dir_estado = dados.join("estado");
        if reparar {
            criar_maildir(&raiz.join(TODOS))?;
            criar_maildir(&raiz.join(APAGADOS))?;
            criar_dir(&dir_estado)?;
            for e in fs::read_dir(raiz.join(TODOS).join("tmp"))? {
                let e = e?;
                if e.file_type()?.is_file() {
                    fs::remove_file(e.path())?;
                }
            }
        }
        let arquivo_estado = dir_estado.join("estado.json");
        let estado: Estado = match fs::read(&arquivo_estado) {
            Ok(b) => serde_json::from_slice(&b).map_err(|e| {
                io::Error::new(
                    io::ErrorKind::InvalidData,
                    format!("{}: {e}", arquivo_estado.display()),
                )
            })?,
            Err(e) if e.kind() == io::ErrorKind::NotFound => Estado::default(),
            Err(e) => return Err(e),
        };
        let mut a = Arquivo {
            raiz,
            arquivo_estado,
            history_id: estado.history_id,
            ultimo_sucesso: estado.ultimo_sucesso,
            pastas: estado.pastas,
            msgs: HashMap::new(),
        };
        let todos = a.raiz.join(TODOS);
        for nome in listar_cur(&todos)? {
            if let Some((id, base, flags)) = ler_nome(&nome) {
                let tamanho = fs::metadata(todos.join("cur").join(&nome))?.len();
                a.msgs.insert(
                    id,
                    Mensagem {
                        base,
                        flags,
                        labels: BTreeSet::new(),
                        apagada: false,
                        tamanho,
                    },
                );
            }
        }
        let mut pastas: Vec<(Option<String>, String)> = a
            .pastas
            .iter()
            .map(|(id, p)| (Some(id.clone()), p.clone()))
            .collect();
        pastas.push((None, APAGADOS.to_string()));
        for (label, pasta) in pastas {
            let dir = a.raiz.join(&pasta);
            for nome in listar_cur(&dir)? {
                let Some((id, _, flags)) = ler_nome(&nome) else {
                    continue;
                };
                let Some(m) = a.msgs.get_mut(&id) else {
                    continue;
                };
                match &label {
                    Some(l) => {
                        m.labels.insert(l.clone());
                    }
                    None => m.apagada = true,
                }
                if reparar && flags != m.flags {
                    let certo = m.nome();
                    ignorar_existente(fs::hard_link(
                        todos.join("cur").join(&certo),
                        dir.join("cur").join(&certo),
                    ))?;
                    ignorar_inexistente(fs::remove_file(dir.join("cur").join(&nome)))?;
                }
            }
        }
        Ok(a)
    }

    pub fn raiz(&self) -> &Path {
        &self.raiz
    }

    pub fn history_id(&self) -> Option<&str> {
        self.history_id.as_deref()
    }

    pub fn pastas(&self) -> &BTreeMap<String, String> {
        &self.pastas
    }

    pub fn mensagem(&self, id: &str) -> Option<&Mensagem> {
        self.msgs.get(id)
    }

    pub fn contem(&self, id: &str) -> bool {
        self.msgs.contains_key(id)
    }

    pub fn ids(&self) -> impl Iterator<Item = &String> {
        self.msgs.keys()
    }

    pub fn quantas(&self) -> usize {
        self.msgs.len()
    }

    pub fn apagadas(&self) -> usize {
        self.msgs.values().filter(|m| m.apagada).count()
    }

    pub fn bytes(&self) -> u64 {
        self.msgs.values().map(|m| m.tamanho).sum()
    }

    /// Hora em que a última volta bem-sucedida terminou (do estado em disco).
    pub fn ultimo_sucesso(&self) -> Option<u64> {
        self.ultimo_sucesso
    }

    /// Fim de uma volta que deu certo: o historyId avança e a hora fica
    /// gravada.
    pub fn concluir(&mut self, history_id: String) -> io::Result<()> {
        self.history_id = Some(history_id);
        self.ultimo_sucesso = Some(agora_unix());
        self.salvar()
    }

    /// Grava o estado (historyId, hora do último sucesso e pastas) por troca
    /// atômica.
    fn salvar(&mut self) -> io::Result<()> {
        let e = Estado {
            history_id: self.history_id.clone(),
            ultimo_sucesso: self.ultimo_sucesso,
            pastas: self.pastas.clone(),
        };
        let tmp = self.arquivo_estado.with_extension("json.tmp");
        let mut f = OpenOptions::new()
            .write(true)
            .create(true)
            .truncate(true)
            .mode(MODO_ARQUIVO)
            .open(&tmp)?;
        f.write_all(&serde_json::to_vec_pretty(&e).map_err(io::Error::other)?)?;
        f.sync_all()?;
        fs::rename(&tmp, &self.arquivo_estado)?;
        if let Some(dir) = self.arquivo_estado.parent() {
            sincronizar_dir(dir)?;
        }
        Ok(())
    }

    /// Grava uma mensagem nova em `Todos` (tmp, fsync, rename) e a põe nas
    /// pastas das labels. Já existe: só acerta labels e flags.
    pub fn gravar(
        &mut self,
        id: &str,
        internal_ms: u64,
        bruto: &[u8],
        labels_gmail: &[String],
    ) -> io::Result<()> {
        if !self.contem(id) {
            let base = base_de(id, internal_ms);
            let flags = flags_de(labels_gmail);
            let todos = self.raiz.join(TODOS);
            let tmp = todos.join("tmp").join(&base);
            let mut f = OpenOptions::new()
                .write(true)
                .create(true)
                .truncate(true)
                .mode(MODO_ARQUIVO)
                .open(&tmp)?;
            f.write_all(bruto)?;
            // o Dovecot usa a data de modificação como INTERNALDATE
            f.set_modified(UNIX_EPOCH + Duration::from_millis(internal_ms))?;
            f.sync_all()?;
            drop(f);
            let cur = todos.join("cur");
            fs::rename(&tmp, cur.join(nome_arquivo(&base, &flags)))?;
            sincronizar_dir(&cur)?;
            self.msgs.insert(
                id.to_string(),
                Mensagem {
                    base,
                    flags,
                    labels: BTreeSet::new(),
                    apagada: false,
                    tamanho: bruto.len() as u64,
                },
            );
        }
        self.atualizar(id, labels_gmail)
    }

    /// Acerta flags e pastas pelo estado atual da mensagem no Gmail. Se ela
    /// estava em `Apagados no Gmail` (lixeira e de volta), sai de lá.
    pub fn atualizar(&mut self, id: &str, labels_gmail: &[String]) -> io::Result<()> {
        let labels = labels_gmail
            .iter()
            .filter(|l| self.pastas.contains_key(*l))
            .cloned()
            .collect();
        self.aplicar(id, Some(flags_de(labels_gmail)), labels, false)
    }

    /// A mensagem saiu do Gmail: sai das pastas das labels e entra em
    /// `Apagados no Gmail`. A cópia em `Todos` fica.
    pub fn marcar_apagada(&mut self, id: &str) -> io::Result<()> {
        self.aplicar(id, None, BTreeSet::new(), true)
    }

    fn caminhos(&self, labels: &BTreeSet<String>, apagada: bool) -> BTreeSet<String> {
        let mut c: BTreeSet<String> = labels
            .iter()
            .filter_map(|l| self.pastas.get(l).cloned())
            .collect();
        if apagada {
            c.insert(APAGADOS.to_string());
        }
        c
    }

    fn aplicar(
        &mut self,
        id: &str,
        flags: Option<String>,
        labels: BTreeSet<String>,
        apagada: bool,
    ) -> io::Result<()> {
        let Some(velha) = self.msgs.get(id).cloned() else {
            return Ok(());
        };
        let nova = Mensagem {
            flags: flags.unwrap_or_else(|| velha.flags.clone()),
            labels,
            apagada,
            ..velha.clone()
        };
        if nova == velha {
            return Ok(());
        }
        let (nome_velho, nome_novo) = (velha.nome(), nova.nome());
        let renomear = nome_velho != nome_novo;
        let cur_todos = self.raiz.join(TODOS).join("cur");
        if renomear {
            fs::rename(cur_todos.join(&nome_velho), cur_todos.join(&nome_novo))?;
        }
        let antes = self.caminhos(&velha.labels, velha.apagada);
        let depois = self.caminhos(&nova.labels, nova.apagada);
        for p in &antes {
            if renomear || !depois.contains(p) {
                let link = self.raiz.join(p).join("cur").join(&nome_velho);
                ignorar_inexistente(fs::remove_file(link))?;
            }
        }
        for p in &depois {
            if renomear || !antes.contains(p) {
                let dir = self.raiz.join(p);
                criar_maildir(&dir)?;
                ignorar_existente(fs::hard_link(
                    cur_todos.join(&nome_novo),
                    dir.join("cur").join(&nome_novo),
                ))?;
            }
        }
        self.msgs.insert(id.to_string(), nova);
        Ok(())
    }

    /// Troca o mapa label → pasta (labels criadas, renomeadas ou apagadas no
    /// Gmail): os links mudam de pasta, as pastas novas nascem vazias e as que
    /// sobraram vazias saem. Só links e diretórios vazios: `Todos` nunca.
    pub fn remapear(&mut self, novas: BTreeMap<String, String>) -> io::Result<()> {
        if novas == self.pastas {
            return Ok(());
        }
        let velhas = std::mem::replace(&mut self.pastas, novas);
        let cur_todos = self.raiz.join(TODOS).join("cur");
        for p in self.pastas.values() {
            criar_maildir(&self.raiz.join(p))?;
        }
        let mudadas: Vec<(&String, &String)> = velhas
            .iter()
            .filter(|(label, velho)| self.pastas.get(*label) != Some(*velho))
            .collect();
        // Primeiro tira todos os links velhos, depois põe os novos: numa troca
        // (a vai para a pasta de b e b para a de a) a ordem inversa apagaria o
        // link recém-criado de uma mensagem que está nas duas.
        for (label, velho) in &mudadas {
            for m in self.msgs.values().filter(|m| m.labels.contains(*label)) {
                ignorar_inexistente(fs::remove_file(
                    self.raiz.join(velho).join("cur").join(m.nome()),
                ))?;
            }
        }
        for (label, _) in &mudadas {
            let novo = self.pastas.get(*label);
            for m in self.msgs.values_mut() {
                if !m.labels.contains(*label) {
                    continue;
                }
                match novo {
                    Some(n) => {
                        let nome = m.nome();
                        ignorar_existente(fs::hard_link(
                            cur_todos.join(&nome),
                            self.raiz.join(n).join("cur").join(&nome),
                        ))?
                    }
                    None => {
                        m.labels.remove(*label);
                    }
                }
            }
        }
        let sobras: BTreeSet<String> = mudadas.iter().map(|(_, v)| (*v).clone()).collect();
        let em_uso: BTreeSet<&String> = self.pastas.values().collect();
        for p in sobras.iter().filter(|p| !em_uso.contains(p)) {
            self.remover_se_vazia(p);
        }
        self.salvar()
    }

    /// Tira `cur`, `new`, `tmp` e o diretório, e sobe pelos pais, enquanto
    /// estiverem vazios e não forem pasta de alguma label. `remove_dir` só
    /// apaga diretório vazio, então nada com conteúdo some por aqui.
    fn remover_se_vazia(&self, relativo: &str) {
        let em_uso: BTreeSet<&str> = self.pastas.values().map(String::as_str).collect();
        let dir = self.raiz.join(relativo);
        for sub in ["cur", "new", "tmp"] {
            let _ = fs::remove_dir(dir.join(sub));
        }
        let mut atual = PathBuf::from(relativo);
        loop {
            let texto = atual.to_string_lossy().to_string();
            if texto.is_empty()
                || em_uso.contains(texto.as_str())
                || RESERVADOS.contains(&texto.as_str())
                || fs::remove_dir(self.raiz.join(&atual)).is_err()
            {
                break;
            }
            if !atual.pop() {
                break;
            }
        }
    }
}

/// Segundos desde a época, para as métricas.
pub fn agora_unix() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_secs())
        .unwrap_or(0)
}

#[cfg(test)]
mod testes {
    use super::*;
    use std::os::unix::fs::MetadataExt;

    pub struct DirTemp(PathBuf);

    impl DirTemp {
        pub fn novo() -> DirTemp {
            use std::sync::atomic::{AtomicU32, Ordering};
            static N: AtomicU32 = AtomicU32::new(0);
            let p = std::env::temp_dir().join(format!(
                "arquivista-teste-{}-{}",
                std::process::id(),
                N.fetch_add(1, Ordering::Relaxed)
            ));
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

    fn s(v: &[&str]) -> Vec<String> {
        v.iter().map(|x| x.to_string()).collect()
    }

    fn label(id: &str, nome: &str, tipo: &str) -> Label {
        Label {
            id: id.into(),
            name: nome.into(),
            tipo: tipo.into(),
        }
    }

    fn labels_basicas() -> Vec<Label> {
        vec![
            label("INBOX", "INBOX", "system"),
            label("SENT", "SENT", "system"),
            label("UNREAD", "UNREAD", "system"),
            label("STARRED", "STARRED", "system"),
            label("CATEGORY_SOCIAL", "CATEGORY_SOCIAL", "system"),
            label("Label_1", "contato", "user"),
            label("Label_2", "contato/japones", "user"),
        ]
    }

    fn arquivo(d: &DirTemp) -> Arquivo {
        let mut a = Arquivo::abrir(&d.0, true).unwrap();
        a.remapear(mapear_pastas(&labels_basicas())).unwrap();
        a
    }

    fn arquivos_em(a: &Arquivo, pasta: &str) -> Vec<String> {
        let mut v = listar_cur(&a.raiz().join(pasta)).unwrap();
        v.sort();
        v
    }

    #[test]
    fn nomes_ida_e_volta() {
        let b = base_de("18c2f0a1b2", 1_700_000_123_456);
        assert_eq!(b, "1700000123.18c2f0a1b2.arquivista");
        let n = nome_arquivo(&b, "FS");
        assert_eq!(
            ler_nome(&n),
            Some(("18c2f0a1b2".into(), b.clone(), "FS".into()))
        );
        assert_eq!(
            ler_nome("1700000123.18c2.arquivista:2,"),
            Some((
                "18c2".into(),
                "1700000123.18c2.arquivista".into(),
                "".into()
            ))
        );
        for estranho in [
            "1700000123.x.mbsync:2,S",
            "abc.18c2.arquivista:2,S",
            "1700000123..arquivista:2,S",
            "1700000123.18c2.arquivista",
            "1700000123.18c2.arquivista:2,s",
            ".mbsyncstate",
        ] {
            assert_eq!(ler_nome(estranho), None, "{estranho}");
        }
    }

    #[test]
    fn flags_pelas_labels() {
        assert_eq!(flags_de(&s(&["INBOX", "UNREAD"])), "");
        assert_eq!(flags_de(&s(&["INBOX"])), "S");
        assert_eq!(flags_de(&s(&["STARRED", "UNREAD"])), "F");
        assert_eq!(flags_de(&s(&["STARRED"])), "FS");
    }

    #[test]
    fn caminhos_das_labels_nao_escapam_nem_colidem() {
        assert_eq!(caminho_label("contato/japones"), "contato/japones");
        assert_eq!(caminho_label("../../etc"), "_./_./etc");
        assert_eq!(caminho_label(".oculta"), "_oculta");
        assert_eq!(caminho_label("a//b"), "a/_/b");
        assert_eq!(caminho_label("a/new"), "a/new_");
        assert_eq!(caminho_label("cur"), "cur_");
        assert_eq!(caminho_label("x\ny"), "x_y");
        assert_eq!(caminho_label("todos/x"), "todos (label)/x");
        assert_eq!(caminho_label("Inbox"), "Inbox (label)");
        assert_eq!(caminho_label("Enviados"), "Enviados (label)");
        assert_eq!(
            caminho_label("Apagados no Gmail"),
            "Apagados no Gmail (label)"
        );
    }

    #[test]
    fn mapa_so_com_pastas_e_sem_repetir() {
        let mut l = labels_basicas();
        l.push(label("Label_3", "a/new", "user"));
        l.push(label("Label_4", "a/new_", "user"));
        let m = mapear_pastas(&l);
        assert_eq!(m.get("INBOX").unwrap(), "INBOX");
        assert_eq!(m.get("SENT").unwrap(), "Enviados");
        assert_eq!(m.get("Label_2").unwrap(), "contato/japones");
        assert_eq!(m.get("Label_3").unwrap(), "a/new_");
        assert_eq!(m.get("Label_4").unwrap(), "a/new_ (2)");
        for fora in ["UNREAD", "STARRED", "CATEGORY_SOCIAL"] {
            assert!(!m.contains_key(fora), "{fora}");
        }
    }

    #[test]
    fn grava_uma_copia_e_links_nas_pastas() {
        let d = DirTemp::novo();
        let mut a = arquivo(&d);
        a.gravar(
            "aa1",
            1_700_000_000_000,
            b"Subject: oi\r\n\r\nx",
            &s(&["INBOX", "Label_2", "UNREAD"]),
        )
        .unwrap();
        let nome = "1700000000.aa1.arquivista:2,";
        assert_eq!(arquivos_em(&a, TODOS), vec![nome]);
        assert_eq!(arquivos_em(&a, "INBOX"), vec![nome]);
        assert_eq!(arquivos_em(&a, "contato/japones"), vec![nome]);
        assert!(arquivos_em(&a, "contato").is_empty());
        let todos = fs::metadata(a.raiz().join(TODOS).join("cur").join(nome)).unwrap();
        let link = fs::metadata(a.raiz().join("INBOX/cur").join(nome)).unwrap();
        assert_eq!(todos.ino(), link.ino(), "hardlink, não cópia");
        assert_eq!(todos.nlink(), 3);
        assert_eq!(todos.mode() & 0o777, 0o640);
        assert_eq!(
            todos.modified().unwrap(),
            UNIX_EPOCH + Duration::from_secs(1_700_000_000)
        );
        assert!(
            fs::read_dir(a.raiz().join("Todos/tmp"))
                .unwrap()
                .next()
                .is_none()
        );
        assert_eq!(a.bytes(), 16);
        // gravar de novo não duplica
        a.gravar(
            "aa1",
            1_700_000_000_000,
            b"outro",
            &s(&["INBOX", "Label_2", "UNREAD"]),
        )
        .unwrap();
        assert_eq!(arquivos_em(&a, TODOS), vec![nome]);
    }

    #[test]
    fn flags_e_labels_mudam_so_os_links() {
        let d = DirTemp::novo();
        let mut a = arquivo(&d);
        a.gravar("aa1", 1_000, b"x", &s(&["INBOX", "UNREAD"]))
            .unwrap();
        a.atualizar("aa1", &s(&["Label_1", "STARRED"])).unwrap();
        let nome = "1.aa1.arquivista:2,FS";
        assert_eq!(arquivos_em(&a, TODOS), vec![nome]);
        assert!(arquivos_em(&a, "INBOX").is_empty());
        assert_eq!(arquivos_em(&a, "contato"), vec![nome]);
    }

    #[test]
    fn apagada_no_gmail_fica_em_todos() {
        let d = DirTemp::novo();
        let mut a = arquivo(&d);
        a.gravar("aa1", 1_000, b"x", &s(&["INBOX", "Label_1"]))
            .unwrap();
        a.marcar_apagada("aa1").unwrap();
        let nome = "1.aa1.arquivista:2,S";
        assert_eq!(arquivos_em(&a, TODOS), vec![nome]);
        assert_eq!(arquivos_em(&a, APAGADOS), vec![nome]);
        assert!(arquivos_em(&a, "INBOX").is_empty());
        assert!(arquivos_em(&a, "contato").is_empty());
        assert_eq!(a.apagadas(), 1);
        // voltou da lixeira
        a.atualizar("aa1", &s(&["INBOX"])).unwrap();
        assert!(arquivos_em(&a, APAGADOS).is_empty());
        assert_eq!(arquivos_em(&a, "INBOX"), vec![nome]);
    }

    #[test]
    fn label_renomeada_apagada_e_recriada() {
        let d = DirTemp::novo();
        let mut a = arquivo(&d);
        a.gravar("aa1", 1_000, b"x", &s(&["Label_2"])).unwrap();
        a.gravar("aa2", 2_000, b"y", &s(&["Label_1"])).unwrap();
        // renomeada: contato/japones -> contato/nihongo
        let mut l = labels_basicas();
        l[6].name = "contato/nihongo".into();
        a.remapear(mapear_pastas(&l)).unwrap();
        assert_eq!(
            arquivos_em(&a, "contato/nihongo"),
            vec!["1.aa1.arquivista:2,S"]
        );
        assert!(!a.raiz().join("contato/japones").exists());
        assert_eq!(arquivos_em(&a, "contato"), vec!["2.aa2.arquivista:2,S"]);
        // apagada: a pasta sai, a mensagem fica em Todos
        l.remove(6);
        a.remapear(mapear_pastas(&l)).unwrap();
        assert!(!a.raiz().join("contato/nihongo").exists());
        assert!(
            a.raiz().join("contato/cur").exists(),
            "a pasta pai é outra label"
        );
        assert_eq!(arquivos_em(&a, TODOS).len(), 2);
        assert!(a.mensagem("aa1").unwrap().labels.is_empty());
        // recriada com outro id (o caso que quebra o mbsync: UIDVALIDITY)
        l.push(label("Label_9", "contato/japones", "user"));
        a.remapear(mapear_pastas(&l)).unwrap();
        a.atualizar("aa1", &s(&["Label_9"])).unwrap();
        assert_eq!(
            arquivos_em(&a, "contato/japones"),
            vec!["1.aa1.arquivista:2,S"]
        );
        // e o estado em disco reconstrói o mesmo
        let b = Arquivo::abrir(&d.0, true).unwrap();
        assert_eq!(b.mensagem("aa1"), a.mensagem("aa1"));
        assert_eq!(b.pastas(), a.pastas());
    }

    #[test]
    fn pai_sem_label_some_junto_quando_vazio() {
        let d = DirTemp::novo();
        let mut a = Arquivo::abrir(&d.0, true).unwrap();
        let mut l = vec![label("Label_5", "projetos/x/y", "user")];
        a.remapear(mapear_pastas(&l)).unwrap();
        assert!(a.raiz().join("projetos/x/y/cur").exists());
        l.clear();
        a.remapear(mapear_pastas(&l)).unwrap();
        assert!(!a.raiz().join("projetos").exists());
        assert!(a.raiz().join(TODOS).join("cur").exists());
    }

    #[test]
    fn reabrir_reconstroi_e_repara() {
        let d = DirTemp::novo();
        let mut a = arquivo(&d);
        a.gravar("aa1", 1_000, b"x", &s(&["INBOX", "UNREAD"]))
            .unwrap();
        a.gravar("aa2", 2_000, b"yy", &s(&["Label_1"])).unwrap();
        a.marcar_apagada("aa2").unwrap();
        a.concluir("777".into()).unwrap();
        // crash 1: gravação pela metade no tmp
        fs::write(a.raiz().join("Todos/tmp/3.aa3.arquivista"), b"pela metade").unwrap();
        // crash 2: renomeou em Todos (lida) e não nas pastas
        fs::rename(
            a.raiz().join("Todos/cur/1.aa1.arquivista:2,"),
            a.raiz().join("Todos/cur/1.aa1.arquivista:2,S"),
        )
        .unwrap();
        // arquivo de outra ferramenta: fica onde está
        fs::write(a.raiz().join("INBOX/cur/.mbsyncstate"), b"").unwrap();

        let b = Arquivo::abrir(&d.0, true).unwrap();
        assert_eq!(b.history_id(), Some("777"));
        assert!(b.ultimo_sucesso().unwrap() > 1_700_000_000);
        assert_eq!(b.quantas(), 2);
        assert_eq!(b.bytes(), 3);
        assert_eq!(b.mensagem("aa1").unwrap().flags, "S");
        assert_eq!(
            b.mensagem("aa1").unwrap().labels,
            BTreeSet::from(["INBOX".to_string()])
        );
        assert!(b.mensagem("aa2").unwrap().apagada);
        assert!(
            fs::read_dir(b.raiz().join("Todos/tmp"))
                .unwrap()
                .next()
                .is_none()
        );
        assert_eq!(
            arquivos_em(&b, "INBOX"),
            vec![".mbsyncstate", "1.aa1.arquivista:2,S"]
        );
    }

    #[test]
    fn so_leitura_nao_cria_nem_mexe() {
        let d = DirTemp::novo();
        let b = Arquivo::abrir(&d.0, false).unwrap();
        assert_eq!(b.quantas(), 0);
        assert!(!d.0.join("maildir").exists());
        assert!(!d.0.join("estado").exists());
    }
}
