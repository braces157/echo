use crate::config::DemoProviderConfig;
use crate::provider::{
    ProviderError, ProviderStatus, TranscriptionProvider, TranscriptionRequest,
};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;
use std::thread;
use std::time::{Duration, Instant};

pub struct DemoProvider {
    config: DemoProviderConfig,
}

impl DemoProvider {
    pub fn new(config: DemoProviderConfig) -> Self {
        Self { config }
    }
}

impl TranscriptionProvider for DemoProvider {
    fn display_name(&self) -> String {
        "Demo Mode".to_string()
    }

    fn is_demo(&self) -> bool {
        true
    }

    fn status(&self) -> ProviderStatus {
        ProviderStatus::Ready
    }

    fn transcribe(
        &self,
        request: &TranscriptionRequest,
        cancelled: &Arc<AtomicBool>,
    ) -> Result<String, ProviderError> {
        let started = Instant::now();
        let delay = Duration::from_millis(self.config.delay_ms.min(4000));
        let slice = Duration::from_millis(25);
        while started.elapsed() < delay {
            if cancelled.load(Ordering::Acquire) {
                return Err(ProviderError::new("Cancelled", "Cancelled by user", false));
            }
            thread::sleep(slice);
        }

        if cancelled.load(Ordering::Acquire) {
            return Err(ProviderError::new("Cancelled", "Cancelled by user", false));
        }

        let dur_s = format!("{:.1}", request.duration_ms as f64 / 1000.0);
        Ok(self.config.text.replace("{duration_s}", &dur_s))
    }
}
