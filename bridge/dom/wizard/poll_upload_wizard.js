(menuAlreadyClicked, dismissFeatureNotice) => {/* studio-wizard-helpers */
    const modal = findBlockingModal();
    if (modal) {
        if (/you already have access to this feature/i.test(modal.text)) {
            const confirm = Array.from(modal.element.querySelectorAll('button, ytcp-button'))
                .find(el => norm(el.textContent) === "got it" && isUsable(el));
            if (confirm) {
                if (dismissFeatureNotice) confirm.click();
                return JSON.stringify({ok: true, status: "waiting", mutated: Boolean(dismissFeatureNotice)});
            }
        }
        return JSON.stringify({ok: false, error: "blocking modal dialog: " + modal.text});
    }
    if (isFilePickerReady()) {
        return JSON.stringify({ok: true, status: "ready", mutated: false});
    }
    if (!menuAlreadyClicked && clickUploadMenuItem()) {
        const postMenuModal = findBlockingModal();
        if (postMenuModal) {
            return JSON.stringify({ok: false, error: "blocking modal dialog: " + postMenuModal.text});
        }
        return JSON.stringify({ok: true, status: isFilePickerReady() ? "ready" : "clicked_menu"});
    }
    return JSON.stringify({ok: true, status: "waiting", mutated: false});
}
