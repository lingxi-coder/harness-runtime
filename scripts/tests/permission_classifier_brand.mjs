// Keep reference paths and the runtime's two text substitutions identical
// across releases. CLI defaults remain the unmodified external vocabulary.
export const referenceConfigDirectory = '.claude';
export const productConfigDirectory = '.lingxi';
export function productDiagnostic(text) {
  return text
    .replaceAll('Claude requested permissions', 'LingXi requested permissions')
    .replaceAll('Claude Code auto mode classifier', 'LingXi auto mode classifier');
}
export function brandClassifier(text) {
  return text
    .replaceAll('Claude Code', 'LingXi')
    .replaceAll(referenceConfigDirectory, productConfigDirectory);
}
