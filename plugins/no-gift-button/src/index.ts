// @description Removes the Nitro Gift button from the chat box
// @version 1.0.0
// @author CateDesu

const remove = phoenix.ui.hide("composer.gift");

phoenix.onUnload(() => {
  remove();
});
