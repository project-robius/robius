use crate::{notification::is_valid_id, Error, Result, Urgency};

/// What `request_permission` asks the OS for.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct PermissionOptions {
    pub(crate) provisional: bool,
    pub(crate) critical_alerts: bool,
    pub(crate) provides_app_settings: bool,
}

impl PermissionOptions {
    /// The regular permission, prompting the user where the platform does.
    pub fn new() -> Self {
        Self::default()
    }

    /// Never prompts; Apple grants quiet (provisional) delivery instead.
    #[must_use]
    pub fn set_provisional(mut self, provisional: bool) -> Self {
        self.provisional = provisional;
        self
    }

    /// Also asks for critical alerts (Apple, needs the critical-alerts entitlement).
    #[must_use]
    pub fn set_critical_alerts(mut self, critical_alerts: bool) -> Self {
        self.critical_alerts = critical_alerts;
        self
    }

    /// Tells Apple's settings UI that the app has its own notification settings screen.
    #[must_use]
    pub fn set_provides_app_settings(mut self, provides: bool) -> Self {
        self.provides_app_settings = provides;
        self
    }
}

/// What a settings query or settings screen is about.
#[derive(Clone, Debug, PartialEq, Eq)]
#[non_exhaustive]
pub enum SettingsScope {
    /// The app's overall notification settings.
    App,
    /// One [`NotificationChannel`](crate::NotificationChannel)'s settings.
    Channel {
        /// The channel's id.
        channel_id: String,
    },
    /// One [`Conversation`](crate::Conversation)'s settings within a channel (Android 11+).
    Conversation {
        /// The id of the channel the conversation's notifications were shown in.
        channel_id: String,
        /// The conversation's id.
        conversation_id: String,
    },
}

impl SettingsScope {
    pub(crate) fn validate(&self) -> Result<()> {
        let valid = match self {
            SettingsScope::App => true,
            SettingsScope::Channel { channel_id } => is_valid_id(channel_id),
            SettingsScope::Conversation {
                channel_id,
                conversation_id,
            } => is_valid_id(channel_id) && is_valid_id(conversation_id),
        };
        if valid {
            Ok(())
        } else {
            Err(Error::InvalidNotification)
        }
    }
}

/// The user's notification settings, as far as the platform reports them; `None` where it doesn't.
#[derive(Clone, Debug, PartialEq, Eq)]
#[non_exhaustive]
pub struct NotificationSettings {
    /// Whether notifications in this scope can be shown at all.
    pub enabled: bool,
    /// The user's effective urgency for the channel or conversation (Android).
    pub urgency: Option<Urgency>,
    /// Whether sound is allowed.
    pub sound_enabled: Option<bool>,
    /// Whether badges are allowed.
    pub badge_enabled: Option<bool>,
    /// Whether the user changed these settings from what the app created (Android 10+).
    pub customized_by_user: Option<bool>,
    /// Whether the user marked this conversation as a priority one (Android 11+).
    pub priority_conversation: Option<bool>,
}
