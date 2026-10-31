'use strict';

const config = require('@silvermine/eslint-config'),
      node = require('@silvermine/eslint-config/partials/node');

module.exports = [
   {
      ignores: [
         '**/dist/**',
         '**/coverage/**',
         '**/node_modules/**',
         '**/*.d.ts',
      ],
   },
   ...config,
   { ...node },
   {
      files: [ '**/*.ts' ],
      languageOptions: {
         parserOptions: {
            project: 'tsconfig.json',
         },
      },
   },
];
