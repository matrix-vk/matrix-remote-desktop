import { fileURLToPath } from 'node:url';
import { defineConfig } from 'vite';

export default defineConfig(({ mode }) => {
  if (!['admin', 'download'].includes(mode)) {
    throw new Error('Build mode must be admin or download');
  }
  return {
    root: fileURLToPath(new URL(`./pages/${mode}/`, import.meta.url)),
    base: `/${mode}/`,
    build: {
      outDir: fileURLToPath(new URL(`./dist/${mode}/`, import.meta.url)),
      emptyOutDir: true,
      rollupOptions: {
        output: {
          entryFileNames: 'assets/app.js',
          assetFileNames: 'assets/app[extname]',
        },
      },
    },
  };
});
