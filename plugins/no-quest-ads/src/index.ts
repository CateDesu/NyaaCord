// @description Hides the Quest bar above your voice controls, including active Quest progress
// @version 1.0.0
// @author CateDesu

const restore = phoenix.ui.hide("quests.bar");
phoenix.onUnload(restore);
