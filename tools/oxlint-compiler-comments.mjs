import { definePlugin } from "@oxlint/plugins";

const JS_FILE = /\.[cm]?jsx?$/u;
// TypeScript tests the pragma boundary against ASCII letters, without Unicode case folding.
const NO_CHECK = /^\/?[^\S\r\n\u2028\u2029]*@ts-nocheck(?![a-z-])/i;
const NATIVE_TS_NOCHECK = /^[^\S\r\n\u2028\u2029\ufeff]*@ts-nocheck/u;
const LINE_SUPPRESSION = /^(\/*[^\S\r\n\u2028\u2029]*)@ts-(?:ignore|expect-error)/u;
const BLOCK_SUPPRESSION =
  /(?:^([/*]*[^\S\r\n\u2028\u2029]*)|([\r\n\u2028\u2029][^\S\r\n\u2028\u2029]*[/*]*[^\S\r\n\u2028\u2029]*))@ts-(?:ignore|expect-error).*$/u;
const NO_CHECK_MESSAGE = "TypeScript @ts-nocheck comments are prohibited.";
const JS_MESSAGE =
  "TypeScript @ts-ignore and @ts-expect-error comments are prohibited in JavaScript files.";
const HIDDEN_MESSAGE =
  "Use ordinary whitespace before compiler directives so the TypeScript lint rule can check them.";

/** @param {import("@oxlint/plugins").Comment} comment */
function suppressionPrefix(comment) {
  if (comment.type === "Line") {
    return LINE_SUPPRESSION.exec(comment.value)?.[1];
  }
  if (comment.type === "Block") {
    const match = BLOCK_SUPPRESSION.exec(comment.value);
    return match?.[1] ?? match?.[2];
  }
  return undefined;
}

/** @param {import("@oxlint/plugins").Context} context */
function checkSelfDisable(context) {
  const { directives } = context.sourceCode.getDisableDirectives();
  for (const directive of directives) {
    if (directive.type === "enable") {
      continue;
    }
    const rules = directive.value.split(/[,\s]+/u).filter(Boolean);
    if (
      rules.length === 0 ||
      rules.some((rule) => rule === "ban-ts-comment" || rule.endsWith("/ban-ts-comment"))
    ) {
      throw new Error(`Disabling ${context.id} is prohibited in ${context.filename}.`);
    }
  }
}

/** @param {import("@oxlint/plugins").Context} context */
function checkComments(context) {
  const { sourceCode } = context;
  const isJs = JS_FILE.test(context.filename);
  const firstStatement = sourceCode.ast.body[0];
  for (const comment of sourceCode.getAllComments()) {
    const prefix = suppressionPrefix(comment);
    if (
      comment.type === "Line" &&
      (!firstStatement || comment.range[0] < firstStatement.range[0]) &&
      NO_CHECK.test(comment.value) &&
      (isJs || !NATIVE_TS_NOCHECK.test(comment.value))
    ) {
      context.report({ node: comment, message: NO_CHECK_MESSAGE });
    } else if (isJs && prefix !== undefined) {
      context.report({ node: comment, message: JS_MESSAGE });
    } else if (prefix !== undefined && /[\ufeff\r\u2028\u2029]/u.test(prefix)) {
      context.report({ node: comment, message: HIDDEN_MESSAGE });
    }
  }
}

export default definePlugin({
  meta: { name: "compiler-comments" },
  rules: {
    "ban-ts-comment": {
      meta: {
        type: "problem",
        docs: {
          description: "Reject compiler comments missed by native typescript/ban-ts-comment.",
        },
      },
      create(context) {
        return {
          Program() {
            checkSelfDisable(context);
            checkComments(context);
          },
        };
      },
    },
  },
});
