//! Arquivo do Gmail em Maildir pela Gmail API, só leitura: incremental pelo
//! histórico, uma cópia por mensagem e as labels como pastas de hardlinks.
//! Nunca apaga do arquivo e nunca escreve no Gmail.

pub mod arquivo;
pub mod autorizar;
pub mod gmail;
pub mod log;
pub mod metricas;
pub mod sincronizar;
