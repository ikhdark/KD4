//! Owns a bounded sender that keeps reserved cells for control traffic.

use std::sync::Arc;
use std::sync::Mutex;

use tokio::sync::mpsc;

/// Sender for a bounded channel with capacity reserved for control traffic.
pub struct ControlReserveSender<T> {
    pub(super) sender: mpsc::Sender<T>,
    admission: Arc<Mutex<()>>,
}

impl<T> Clone for ControlReserveSender<T> {
    fn clone(&self) -> Self {
        Self {
            sender: self.sender.clone(),
            admission: Arc::clone(&self.admission),
        }
    }
}

impl<T> ControlReserveSender<T> {
    pub fn channel(capacity: usize) -> (Self, mpsc::Receiver<T>) {
        let (sender, receiver) = mpsc::channel(capacity);
        let sender = Self {
            sender,
            admission: Arc::new(Mutex::new(())),
        };
        (sender, receiver)
    }

    /// Serialize the capacity check and reservation across this channel's
    /// cooperating producers. Ordinary sends never borrow a control cell.
    pub fn try_send_with_control_reserve(
        &self,
        message: T,
        control: bool,
        reserve: usize,
    ) -> Result<(), mpsc::error::TrySendError<T>> {
        let _admission = self
            .admission
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        let reserve = reserve.min(self.max_capacity().saturating_sub(1));
        if self.is_closed() {
            return Err(mpsc::error::TrySendError::Closed(message));
        }
        if !control && self.sender.capacity() <= reserve {
            return Err(mpsc::error::TrySendError::Full(message));
        }
        let permit = match self.sender.try_reserve() {
            Ok(permit) => permit,
            Err(mpsc::error::TrySendError::Full(())) => {
                return Err(mpsc::error::TrySendError::Full(message));
            }
            Err(mpsc::error::TrySendError::Closed(())) => {
                return Err(mpsc::error::TrySendError::Closed(message));
            }
        };
        permit.send(message);
        Ok(())
    }

    /// Lifecycle send that may use any available cell without admission locking.
    pub async fn send_unreserved(&self, message: T) -> Result<(), mpsc::error::SendError<T>> {
        self.sender.send(message).await
    }

    pub(super) async fn reserve_unreserved(&self) -> Result<mpsc::Permit<'_, T>, mpsc::error::SendError<()>> {
        self.sender.reserve().await
    }

    pub(super) fn is_closed(&self) -> bool {
        self.sender.is_closed()
    }

    pub(super) fn max_capacity(&self) -> usize {
        self.sender.max_capacity()
    }
}
