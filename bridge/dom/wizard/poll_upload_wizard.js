(menuAlreadyClicked) => {/* studio-wizard-helpers */
    if (isFilePickerReady()) {
        return JSON.stringify({ok: true, status: "ready"});
    }
    if (!menuAlreadyClicked && clickUploadMenuItem()) {
        return JSON.stringify({ok: true, status: isFilePickerReady() ? "ready" : "clicked_menu"});
    }
    return JSON.stringify({ok: true, status: "waiting"});
}
