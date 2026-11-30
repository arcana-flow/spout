(menuAlreadyClicked) => {/* studio-wizard-helpers */
    const modal = findBlockingModal();
    if (modal) {
        return JSON.stringify({ok: false, error: "blocking modal dialog: " + modal.text});
    }
    if (isFilePickerReady()) {
        return JSON.stringify({ok: true, status: "ready"});
    }
    if (!menuAlreadyClicked && clickUploadMenuItem()) {
        const postMenuModal = findBlockingModal();
        if (postMenuModal) {
            return JSON.stringify({ok: false, error: "blocking modal dialog: " + postMenuModal.text});
        }
        return JSON.stringify({ok: true, status: isFilePickerReady() ? "ready" : "clicked_menu"});
    }
    return JSON.stringify({ok: true, status: "waiting"});
}
