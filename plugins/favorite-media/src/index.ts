// @description Adds Discord's favorite star to images and videos on desktop
// @version 1.0.0
// @author CateDesu
// @unlisted

const release = phoenix.ui.favoriteMedia?.();
if (release) phoenix.onUnload(release);
