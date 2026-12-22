use crate::PlatformResult;

pub trait SystemAdapter: Send + Sync {
    fn device_name(&self) -> PlatformResult<String>;
    fn notify(&self, title: &str, body: &str) -> PlatformResult<()>;
}
