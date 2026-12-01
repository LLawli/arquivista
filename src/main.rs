use arquivista::arquivo::Arquivo;
use arquivista::sincronizar::{Config, Sincronizador, espera_depois};
use arquivista::{autorizar, log, metricas};
use std::path::{Path, PathBuf};
use std::process::ExitCode;
use std::sync::atomic::Ordering;

const USO: &str = "\
uso:
  arquivista [rodar]        sincroniza para sempre (config no ambiente, ver .env.example)
  arquivista uma-vez        uma sincronização e sai (0 se deu certo)
  arquivista estado [DIR]   resume o arquivo em disco, sem rede (DIR: ARQUIVISTA_DADOS ou /dados)
  arquivista autorizar <cliente.json> <saida.env> [--porta N]
                    [--escutar ENDEREÇO:PORTA --retorno https://URL]
                            autoriza a conta (gmail.readonly) e grava o .env do container
  arquivista --versao";

fn runtime() -> tokio::runtime::Runtime {
    tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .expect("runtime do tokio")
}

fn main() -> ExitCode {
    let args: Vec<String> = std::env::args().skip(1).collect();
    let a: Vec<&str> = args.iter().map(String::as_str).collect();
    let r = match a.as_slice() {
        ["--versao" | "--version" | "-V"] => {
            println!("arquivista {}", env!("CARGO_PKG_VERSION"));
            Ok(())
        }
        [] | ["rodar"] => rodar(),
        ["uma-vez"] => uma_vez(),
        ["estado"] => estado(&dados_do_ambiente()),
        ["estado", d] => estado(Path::new(d)),
        ["autorizar", cliente, saida, opcoes @ ..] => {
            autorizar::Opcoes::ler(opcoes).and_then(|o| {
                runtime().block_on(autorizar::executar(Path::new(cliente), Path::new(saida), o))
            })
        }
        _ => {
            eprintln!("{USO}");
            return ExitCode::from(2);
        }
    };
    match r {
        Ok(()) => ExitCode::SUCCESS,
        Err(e) => {
            log::erro("fatal", &[("erro", &e)]);
            ExitCode::FAILURE
        }
    }
}

fn dados_do_ambiente() -> PathBuf {
    PathBuf::from(std::env::var("ARQUIVISTA_DADOS").unwrap_or_else(|_| "/dados".into()))
}

fn estado(dados: &Path) -> Result<(), String> {
    let a = Arquivo::abrir(dados, false).map_err(|e| format!("{}: {e}", dados.display()))?;
    println!("arquivo: {}", a.raiz().display());
    println!(
        "history_id: {}",
        a.history_id()
            .unwrap_or("nenhum (próxima volta é completa)")
    );
    println!(
        "mensagens: {} ({} apagadas no Gmail)",
        a.quantas(),
        a.apagadas()
    );
    println!("tamanho: {:.1} MiB", a.bytes() as f64 / 1_048_576.0);
    println!("pastas de label: {}", a.pastas().len());
    Ok(())
}

fn uma_vez() -> Result<(), String> {
    let config = Config::do_ambiente()?;
    let mut s = Sincronizador::new(&config)?;
    runtime().block_on(async {
        let r = s.ciclo().await;
        if let Some(p) = &config.metricas {
            let _ = metricas::gravar(p, &s.metricas.texto());
        }
        match r {
            Ok(r) => {
                log_resumo(&r, &s);
                Ok(())
            }
            Err(e) => Err(e.to_string()),
        }
    })
}

fn log_resumo(r: &arquivista::sincronizar::Resumo, s: &Sincronizador) {
    let d = s.metricas.ultima_duracao_ms.load(Ordering::Relaxed);
    log::info(
        "sincronizado",
        &[
            (
                "modo",
                if r.completa {
                    "completa"
                } else {
                    "incremental"
                },
            ),
            ("tocadas", &r.tocadas.to_string()),
            ("baixadas", &r.baixadas.to_string()),
            ("apagadas", &r.apagadas.to_string()),
            ("mensagens", &s.arquivo().quantas().to_string()),
            ("duracao_ms", &d.to_string()),
        ],
    );
}

fn rodar() -> Result<(), String> {
    let config = Config::do_ambiente()?;
    let mut s = Sincronizador::new(&config)?;
    log::info(
        "iniciado",
        &[
            ("versao", env!("CARGO_PKG_VERSION")),
            ("arquivo", &s.arquivo().raiz().display().to_string()),
            ("mensagens", &s.arquivo().quantas().to_string()),
            ("intervalo_s", &config.intervalo.as_secs().to_string()),
        ],
    );
    runtime().block_on(async {
        use tokio::signal::unix::{SignalKind, signal};
        let mut term = signal(SignalKind::terminate()).map_err(|e| e.to_string())?;
        let mut int = signal(SignalKind::interrupt()).map_err(|e| e.to_string())?;
        if let Some(p) = config.metricas.clone() {
            tokio::spawn(metricas::gravar_sempre(p, s.metricas.clone()));
        }
        loop {
            // Parar no meio de uma volta é seguro: o disco fica consistente a
            // cada mensagem, e o historyId só avança no fim.
            let espera = tokio::select! {
                r = s.ciclo() => match r {
                    Ok(r) => {
                        if r.completa || r.tocadas > 0 {
                            log_resumo(&r, &s);
                        }
                        config.intervalo
                    }
                    Err(e) => {
                        let n = s.metricas.falhas_consecutivas.load(Ordering::Relaxed);
                        let espera = espera_depois(&e, n);
                        log::aviso(
                            "falhou",
                            &[
                                ("erro", &e.to_string()),
                                ("seguidas", &n.to_string()),
                                ("de_novo_em_s", &espera.as_secs().to_string()),
                            ],
                        );
                        espera
                    }
                },
                _ = term.recv() => break,
                _ = int.recv() => break,
            };
            if let Some(p) = &config.metricas {
                let _ = metricas::gravar(p, &s.metricas.texto());
            }
            tokio::select! {
                _ = tokio::time::sleep(espera) => {}
                _ = term.recv() => break,
                _ = int.recv() => break,
            }
        }
        log::info("parado", &[]);
        Ok(())
    })
}
