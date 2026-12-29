//! Доступ к каталогу настроек модификации.
//!
//! Небольшая обёртка над `kv_driver::customization`: нужна, чтобы обработчик
//! не тянул в себя знание о том, где лежит каталог и какие идентификаторы
//! допустимы.

use kv_core::ipc::Target;

/// Есть ли настройка с таким идентификатором.
pub fn exists(id: &str) -> bool {
    kv_driver::customization::catalog()
        .iter()
        .any(|c| c.id == id && c.target != Target::Component)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn известные_идентификаторы_проходят() {
        for id in kv_driver::customization::registry_tweak_ids() {
            assert!(exists(&id), "{id} должен существовать");
        }
    }

    #[test]
    fn выдуманные_отклоняются() {
        assert!(!exists("нет-такой"));
        assert!(!exists(""));
        assert!(!exists("telemetry-service; rm -rf"), "инъекция не проходит");
    }
}
