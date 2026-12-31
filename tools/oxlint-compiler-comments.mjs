import { definePlugin } from "@oxlint/plugins";

// TypeScript accepts text immediately after ignore and expect-error, even without a space.
const suppression = /^[\s/*]*@ts-(?:ignore|expect-error|nocheck\b)/imu;
const message = "Remove the TypeScript suppression and fix the underlying error.";

export default definePlugin({
  meta: { name: "compiler-comments" },
  rules: {
    "no-suppression": {
      create(context) {
        return {
          Program() {
            const { directives } = context.sourceCode.getDisableDirectives();
            for (const comment of context.sourceCode.getAllComments()) {
              if (!suppression.test(comment.value)) {
                continue;
              }
              if (
                directives.some(
                  ({ type, value }) =>
                    type !== "enable" &&
                    (value.trim() === "" || value.split(/[,\s]+/u).includes(context.id)),
                )
              ) {
                // Inline directives can suppress reported diagnostics, but not a failed lint run.
                throw new Error(`${context.filename}:${comment.loc.start.line}: ${message}`);
              }
              context.report({ node: comment, message });
            }
          },
        };
      },
    },
  },
});
