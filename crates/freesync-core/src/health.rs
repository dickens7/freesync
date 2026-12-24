use std::sync::Mutex;

use freesync_protocol::FeatureStatus;

pub(crate) struct ListenerHealth {
    input: Mutex<FeatureStatus>,
    paste: Mutex<FeatureStatus>,
}

impl Default for ListenerHealth {
    fn default() -> Self {
        Self {
            input: Mutex::new(FeatureStatus {
                ready: false,
                message: "正在初始化键鼠监听".into(),
            }),
            paste: Mutex::new(FeatureStatus {
                ready: false,
                message: "正在初始化粘贴监听".into(),
            }),
        }
    }
}

impl ListenerHealth {
    pub fn input(&self) -> FeatureStatus {
        self.input.lock().unwrap_or_else(|p| p.into_inner()).clone()
    }

    pub fn paste(&self) -> FeatureStatus {
        self.paste.lock().unwrap_or_else(|p| p.into_inner()).clone()
    }

    pub fn set_input(&self, ready: bool, message: String) {
        *self.input.lock().unwrap_or_else(|p| p.into_inner()) = FeatureStatus { ready, message };
    }

    pub fn set_paste(&self, ready: bool, message: String) {
        *self.paste.lock().unwrap_or_else(|p| p.into_inner()) = FeatureStatus { ready, message };
    }
}
