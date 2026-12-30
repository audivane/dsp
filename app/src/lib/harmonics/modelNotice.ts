/** Match the model picker when the engine uses the original display names. */
export function modelNotice(message: string): string {
  return message
    .replace("its fitted Approximation", "its fitted parametric model")
    .replace("Auto Circuit selected", "The physical model automatically selected");
}
