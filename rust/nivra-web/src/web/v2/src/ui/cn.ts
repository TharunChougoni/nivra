import { clsx } from "clsx";
import type { ClassValue } from "clsx";
import { extendTailwindMerge } from "tailwind-merge";

// The workspace's own type scale replaces Tailwind's, so teach the merger
// that `text-caption` and `text-gain` are different groups.
const merge = extendTailwindMerge({
  extend: {
    classGroups: {
      "font-size": [
        {
          text: ["caption", "dense", "body", "title", "page", "figure", "hero"],
        },
      ],
    },
  },
});
/** Compose class names; later Tailwind utilities win over earlier ones. */
export const cn = (...values: ClassValue[]) => merge(clsx(values));
