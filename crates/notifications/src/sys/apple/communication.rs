//! Communication notifications (the `apple-communication` feature): a conversation's newest
//! message shows with its sender's avatar, and is donated for Siri and Focus.

use std::{path::Path, time::UNIX_EPOCH};

use objc2::{msg_send, rc::Retained, sel, AnyThread};
use objc2_foundation::{
    ns_string, NSArray, NSData, NSDate, NSDateInterval, NSError, NSObjectProtocol, NSString,
};
use objc2_intents::{
    INImage, INInteraction, INInteractionDirection, INOutgoingMessageType, INPerson,
    INPersonHandle, INPersonHandleType, INSendMessageIntent, INSpeakableString,
};
use objc2_user_notifications::{UNMutableNotificationContent, UNNotificationContent};

use crate::{
    error::build_never_answered_error, hash_fnv1a, notification::NotificationOptions, Result,
};

/// Re-renders `content` as a communication notification, or `None` if it has no message or
/// the system can't (old OS).
pub(super) fn enrich(
    content: &UNMutableNotificationContent,
    options: &NotificationOptions,
) -> Option<Retained<UNNotificationContent>> {
    let conversation = options.conversation.as_ref()?;
    let message = options.newest_message()?;
    // The re-render call only exists on iOS 15+/macOS 12+.
    if !content.respondsToSelector(sel!(contentByUpdatingWithProvider:error:)) {
        return None;
    }
    let is_group = conversation.group_conversation;
    let conversation_image = load_image(conversation.icon.as_deref());
    // A one-to-one chat's avatar stands in for a sender without their own.
    let sender_image = load_image(message.sender.icon.as_deref())
        .or_else(|| conversation_image.clone().filter(|_| !is_group));
    let sender = build_person(
        &message.sender.id,
        Some(&message.sender.name),
        sender_image.as_deref(),
    );
    // A spoken/display name for group chats; 1:1 chats go by the sender.
    let group_name = is_group.then(|| unsafe {
        INSpeakableString::initWithSpokenPhrase(
            INSpeakableString::alloc(),
            &NSString::from_str(&conversation.name),
        )
    });
    // The system only treats the intent as a group message (and shows the
    // group name) when it carries multiple recipients. We don't know the
    // actual members, so hand it two nameless placeholders.
    let recipients = is_group.then(|| {
        NSArray::from_retained_slice(&[
            build_person(&format!("{}#member-1", conversation.id), None, None),
            build_person(&format!("{}#member-2", conversation.id), None, None),
        ])
    });
    let conversation_id = NSString::from_str(&conversation.id);
    // An incoming message in this conversation, from this sender.
    let intent = unsafe {
        INSendMessageIntent::initWithRecipients_outgoingMessageType_content_speakableGroupName_conversationIdentifier_serviceName_sender_attachments(
            INSendMessageIntent::alloc(),
            recipients.as_deref(),
            INOutgoingMessageType::OutgoingMessageText,
            // The text stays out of the system's interaction store.
            None,
            group_name.as_deref(),
            Some(&conversation_id),
            None,
            Some(&sender),
            None,
        )
    };
    // A group chat's avatar hangs off the group-name parameter, not the sender.
    if let Some(image) = conversation_image.filter(|_| is_group) {
        unsafe {
            intent.setImage_forParameterNamed(Some(&image), ns_string!("speakableGroupName"))
        };
    }
    // Donating powers Focus's "allowed people" and Siri suggestions; the
    // notification renders fine even if the donation itself fails.
    let since_epoch = message
        .timestamp
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default();
    // One id per message, so showing it again replaces its donation instead of adding another.
    // Ids can't hold a NUL, so no two messages share a key.
    let key = format!(
        "{}\0{}\0{}",
        conversation.id,
        message.sender.id,
        since_epoch.as_nanos()
    );
    let interaction_id = format!(
        "robius-notifications-message-{:016x}",
        hash_fnv1a(key.bytes())
    );
    // Both calls wait, so the removal lands before this donation, and this donation before the
    // next show's removal.
    super::wait_for_answer(
        |block| unsafe {
            INInteraction::deleteInteractionsWithIdentifiers_completion(
                &super::build_id_list([&interaction_id]),
                Some(block),
            )
        },
        |_: *mut NSError| {},
    );
    let interaction = unsafe {
        let interaction =
            INInteraction::initWithIntent_response(INInteraction::alloc(), &intent, None);
        interaction.setDirection(INInteractionDirection::Incoming);
        interaction.setIdentifier(&NSString::from_str(&interaction_id));
        // So `remove_conversation` can find it again.
        interaction.setGroupIdentifier(Some(&conversation_id));
        let sent_at = NSDate::dateWithTimeIntervalSince1970(since_epoch.as_secs_f64());
        interaction.setDateInterval(Some(&NSDateInterval::initWithStartDate_duration(
            NSDateInterval::alloc(),
            &sent_at,
            0.0,
        )));
        interaction
    };
    super::wait_for_answer(
        |block| unsafe { interaction.donateInteractionWithCompletion(Some(block)) },
        |_: *mut NSError| {},
    );
    // The typed `INSendMessageIntent: UNNotificationContentProviding`
    // conformance lives in a cross-framework category the bindings don't
    // model, so this one call goes through a raw selector.
    let enriched: std::result::Result<Retained<UNNotificationContent>, Retained<NSError>> =
        unsafe { msg_send![content, contentByUpdatingWithProvider: &*intent, error: _] };
    enriched.ok()
}

/// Deletes one conversation's donations, or all of them with `None`, and waits for it.
pub(super) fn delete_donations(conversation_id: Option<&str>) -> Result<()> {
    super::wait_for_answer(
        |block| unsafe {
            match conversation_id {
                Some(id) => INInteraction::deleteInteractionsWithGroupIdentifier_completion(
                    &NSString::from_str(id),
                    Some(block),
                ),
                None => INInteraction::deleteAllInteractionsWithCompletion(Some(block)),
            }
        },
        |error| super::check_error(error, "deleting the donated messages"),
    )
    .unwrap_or_else(|| Err(build_never_answered_error()))
}

/// A person known by `id`, which ties their messages together.
fn build_person(id: &str, name: Option<&str>, image: Option<&INImage>) -> Retained<INPerson> {
    let id = NSString::from_str(id);
    let name = name.map(NSString::from_str);
    unsafe {
        let handle = INPersonHandle::initWithValue_type(
            INPersonHandle::alloc(),
            Some(&id),
            INPersonHandleType::Unknown,
        );
        INPerson::initWithPersonHandle_nameComponents_displayName_image_contactIdentifier_customIdentifier(
            INPerson::alloc(),
            &handle,
            None,
            name.as_deref(),
            image,
            None,
            Some(&id),
        )
    }
}

/// The image at `path`, if it's there and loads.
fn load_image(path: Option<&Path>) -> Option<Retained<INImage>> {
    let bytes = std::fs::read(path?).ok()?;
    Some(unsafe { INImage::imageWithImageData(&NSData::with_bytes(&bytes)) })
}
