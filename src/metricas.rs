//! O arquivo `.prom` para o textfile collector do node-exporter, regravado a
//! cada [`INTERVALO`] por troca atômica (grava ao lado e renomeia). Mesmo
//! durante uma sincronização completa longa ele continua sendo regravado: a
//! data dele é o sinal de vida do processo.

use std::fmt::Write as _;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::time::Duration;

pub const INTERVALO: Duration = Duration::from_secs(30);

#[derive(Default)]
pub struct Metricas {
    pub ultimo_sucesso: AtomicU64,
    pub falhas_consecutivas: AtomicU64,
    pub falhas: AtomicU64,
    pub ciclos: AtomicU64,
    pub baixadas: AtomicU64,
    pub mensagens: AtomicU64,
    pub apagadas: AtomicU64,
    pub bytes: AtomicU64,
    pub ultima_duracao_ms: AtomicU64,
    pub token_ok: AtomicBool,
}

impl Metricas {
    pub fn nova() -> Metricas {
        let m = Metricas::default();
        m.token_ok.store(true, Ordering::Relaxed);
        m
    }

    pub fn texto(&self) -> String {
        let l = |c: &AtomicU64| c.load(Ordering::Relaxed).to_string();
        let mut s = String::new();
        let mut m = |nome: &str, tipo: &str, ajuda: &str, valor: String| {
            let _ = writeln!(s, "# HELP arquivista_{nome} {ajuda}");
            let _ = writeln!(s, "# TYPE arquivista_{nome} {tipo}");
            let _ = writeln!(s, "arquivista_{nome} {valor}");
        };
        m(
            "ultimo_sucesso_timestamp_seconds",
            "gauge",
            "Hora da última sincronização completa ou incremental que terminou bem.",
            l(&self.ultimo_sucesso),
        );
        m(
            "falhas_consecutivas",
            "gauge",
            "Sincronizações seguidas com erro (zera no primeiro sucesso).",
            l(&self.falhas_consecutivas),
        );
        m(
            "falhas_total",
            "counter",
            "Sincronizações com erro.",
            l(&self.falhas),
        );
        m(
            "ciclos_total",
            "counter",
            "Sincronizações tentadas.",
            l(&self.ciclos),
        );
        m(
            "baixadas_total",
            "counter",
            "Mensagens baixadas para o arquivo.",
            l(&self.baixadas),
        );
        m(
            "mensagens",
            "gauge",
            "Mensagens no arquivo (Todos).",
            l(&self.mensagens),
        );
        m(
            "apagadas",
            "gauge",
            "Mensagens do arquivo que não estão mais no Gmail.",
            l(&self.apagadas),
        );
        m(
            "bytes",
            "gauge",
            "Tamanho das mensagens do arquivo.",
            l(&self.bytes),
        );
        m(
            "ultima_duracao_segundos",
            "gauge",
            "Duração da última sincronização.",
            format!(
                "{:.3}",
                self.ultima_duracao_ms.load(Ordering::Relaxed) as f64 / 1000.0
            ),
        );
        m(
            "token_ok",
            "gauge",
            "1 se o Google aceita o refresh token.",
            u8::from(self.token_ok.load(Ordering::Relaxed)).to_string(),
        );
        s
    }
}

/// Grava por troca atômica, 0644 (o node-exporter roda como nobody).
pub fn gravar(caminho: &Path, texto: &str) -> std::io::Result<()> {
    use std::os::unix::fs::PermissionsExt;
    let tmp = caminho.with_extension("prom.tmp");
    std::fs::write(&tmp, texto)?;
    std::fs::set_permissions(&tmp, std::fs::Permissions::from_mode(0o644))?;
    std::fs::rename(&tmp, caminho)
}

pub async fn gravar_sempre(caminho: PathBuf, metricas: Arc<Metricas>) {
    loop {
        if let Err(e) = gravar(&caminho, &metricas.texto()) {
            crate::log::aviso(
                "metricas_sem_gravar",
                &[
                    ("arquivo", &caminho.display().to_string()),
                    ("erro", &e.to_string()),
                ],
            );
        }
        tokio::time::sleep(INTERVALO).await;
    }
}

#[cfg(test)]
mod testes {
    use super::*;

    #[test]
    fn texto_no_formato_do_prometheus() {
        let m = Metricas::nova();
        m.ultimo_sucesso.store(1_700_000_000, Ordering::Relaxed);
        m.ultima_duracao_ms.store(1234, Ordering::Relaxed);
        let t = m.texto();
        assert!(t.contains("arquivista_ultimo_sucesso_timestamp_seconds 1700000000\n"));
        assert!(t.contains("arquivista_ultima_duracao_segundos 1.234\n"));
        assert!(t.contains("arquivista_token_ok 1\n"));
        assert!(t.contains("# TYPE arquivista_falhas_total counter\n"));
        for linha in t.lines().filter(|l| !l.starts_with('#')) {
            let (nome, valor) = linha.split_once(' ').unwrap();
            assert!(nome.starts_with("arquivista_"), "{linha}");
            assert!(valor.parse::<f64>().is_ok(), "{linha}");
        }
    }
}
