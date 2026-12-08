use std::{cell::RefCell, marker::PhantomData};

use block2::RcBlock;
use dispatch2::{run_on_main, DispatchQueue};
use objc2::{
    define_class, msg_send,
    rc::Retained,
    runtime::{Bool, ProtocolObject},
    DefinedClass, MainThreadMarker, MainThreadOnly,
};
use objc2_foundation::{NSDictionary, NSObject, NSObjectProtocol, NSString, NSURL};
use objc2_ui_kit::{
    UIApplication, UIDocumentInteractionController, UIDocumentInteractionControllerDelegate,
    UIViewController, UIWindow,
};

use crate::{Error, Result};

pub(crate) struct Uri<'a, 'b> {
    inner: &'a str,
    phantom: PhantomData<&'b ()>,
}

impl<'a, 'b> Uri<'a, 'b> {
    pub(crate) fn new(inner: &'a str) -> Self {
        Self {
            inner,
            phantom: PhantomData,
        }
    }

    pub(crate) fn is_empty(&self) -> bool {
        self.inner.is_empty()
    }

    pub fn action(self, _: &'b str) -> Self {
        self
    }

    pub fn open<F>(self, on_completion: F) -> Result<()>
    where
        F: Fn(bool) + Send + 'static,
    {
        // iOS requires that we call openURL on the main thread.
        run_on_main(move |mtm| {
            let string = NSString::from_str(self.inner);
            let url = NSURL::URLWithString(&string).ok_or(Error::MalformedUri)?;

            // Other apps can't open this app's files by their URL, so we preview a local file instead.
            if url.isFileURL() {
                return preview_file(mtm, &url, on_completion);
            }

            let application = UIApplication::sharedApplication(mtm);

            let block = RcBlock::new(move |success: Bool| {
                #[cfg(feature = "log")]
                log::trace!("Calling on_completion closure with success: {}", success.as_raw());
                on_completion(success.into());
            });

            unsafe {
                application.openURL_options_completionHandler(
                    &url,
                    &NSDictionary::new(), // no options used currently.
                    Some(&block),
                );
            }
            Ok(())
        })
    }
}

/// The preview that's currently shown, which must stay alive until the user closes it.
struct ActivePreview {
    _controller: Retained<UIDocumentInteractionController>,
    _delegate: Retained<RobiusPreviewDelegate>,
}

thread_local! {
    static ACTIVE_PREVIEW: RefCell<Option<ActivePreview>> = const { RefCell::new(None) };
}

/// Shows a full-screen preview of the given local file, from which the user can also
/// share it or open it in another app.
///
/// If the file can't be previewed, this shows a menu of apps and actions for it instead.
fn preview_file<F>(mtm: MainThreadMarker, url: &NSURL, on_completion: F) -> Result<()>
where
    F: Fn(bool),
{
    let presenter = presenting_view_controller(mtm).ok_or(Error::Unknown)?;
    let controller = UIDocumentInteractionController::interactionControllerWithURL(url, mtm);
    let delegate = RobiusPreviewDelegate::new(mtm, presenter.clone());
    controller.setDelegate(Some(ProtocolObject::from_ref(&*delegate)));
    // This replaces any earlier preview whose menu the user closed without choosing anything.
    ACTIVE_PREVIEW.with(|preview| {
        *preview.borrow_mut() = Some(ActivePreview {
            _controller: controller.clone(),
            _delegate: delegate,
        });
    });

    let shown = controller.presentPreviewAnimated(true)
        || presenter.view().is_some_and(|view| {
            // On iPad, this menu points at its given rect, so we use the middle of the screen.
            let mut rect = view.bounds();
            rect.origin.x += rect.size.width / 2.0;
            rect.origin.y += rect.size.height / 2.0;
            rect.size.width = 0.0;
            rect.size.height = 0.0;
            controller.presentOptionsMenuFromRect_inView_animated(rect, &view, true)
        });
    if !shown {
        ACTIVE_PREVIEW.with(|preview| preview.borrow_mut().take());
    }
    on_completion(shown);
    shown.then_some(()).ok_or(Error::NoHandler)
}

struct PreviewDelegateIvars {
    /// The view controller that presents the preview.
    presenter: Retained<UIViewController>,
}

define_class!(
    #[unsafe(super(NSObject))]
    #[thread_kind = MainThreadOnly]
    #[ivars = PreviewDelegateIvars]
    struct RobiusPreviewDelegate;

    unsafe impl NSObjectProtocol for RobiusPreviewDelegate {}

    unsafe impl UIDocumentInteractionControllerDelegate for RobiusPreviewDelegate {
        #[unsafe(method_id(documentInteractionControllerViewControllerForPreview:))]
        #[allow(non_snake_case)]
        fn documentInteractionControllerViewControllerForPreview(
            &self,
            _: &UIDocumentInteractionController,
        ) -> Retained<UIViewController> {
            self.ivars().presenter.clone()
        }

        #[unsafe(method(documentInteractionControllerDidEndPreview:))]
        #[allow(non_snake_case)]
        fn documentInteractionControllerDidEndPreview(&self, _: &UIDocumentInteractionController) {
            // The controller is still calling this method, so we release it afterwards.
            DispatchQueue::main().exec_async(|| {
                ACTIVE_PREVIEW.with(|preview| preview.borrow_mut().take());
            });
        }
    }
);

impl RobiusPreviewDelegate {
    fn new(mtm: MainThreadMarker, presenter: Retained<UIViewController>) -> Retained<Self> {
        let this = Self::alloc(mtm).set_ivars(PreviewDelegateIvars { presenter });
        unsafe { msg_send![super(this), init] }
    }
}

/// Returns the view controller that's currently on top, from which we can present another one.
fn presenting_view_controller(mtm: MainThreadMarker) -> Option<Retained<UIViewController>> {
    let application = UIApplication::sharedApplication(mtm);
    let mut controller = active_window(&application)?.rootViewController()?;
    while let Some(presented) = controller.presentedViewController() {
        controller = presented;
    }
    Some(controller)
}

fn active_window(application: &UIApplication) -> Option<Retained<UIWindow>> {
    #[allow(deprecated)]
    if let Some(window) = application.keyWindow() {
        return Some(window);
    }

    #[allow(deprecated)]
    let windows = application.windows();
    windows
        .iter()
        .find(|window| window.isKeyWindow())
        .or_else(|| windows.iter().next())
}
