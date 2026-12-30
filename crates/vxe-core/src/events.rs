//! UI 共用的主题类型导出。
//!
//! `theme_schedule` 是主题标识与来源的唯一来源，本模块仅保留重导出。

pub use crate::theme_schedule::{ThemeId, ThemeSource};

#[cfg(test)]
mod tests {
    use super::*;

    fn assert_send_sync_clone<T: Send + Sync + Clone>() {}

    #[test]
    fn theme_types_remain_reexported() {
        assert_send_sync_clone::<ThemeId>();
        assert_send_sync_clone::<ThemeSource>();
        assert_eq!(ThemeId::Light, crate::theme_schedule::ThemeId::Light);
        assert_eq!(
            ThemeSource::Manual,
            crate::theme_schedule::ThemeSource::Manual
        );
    }
}
