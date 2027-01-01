// Content blocks of MCP tool results, interchangeable with `ContentBlock` of @modelcontextprotocol/sdk.
// That type's optional fields admit `undefined`, which matters under `exactOptionalPropertyTypes`.

/** Hints for how a client should use or display a block. */
type Annotations = {
  /** Intended readers of the content. */
  audience?: ("user" | "assistant")[] | undefined;
  /** Importance from 0 (optional) to 1 (required). */
  priority?: number | undefined;
  /** ISO 8601 time of the last modification. */
  lastModified?: string | undefined;
};

/** Fields every block may carry. */
type BlockMetadata = {
  annotations?: Annotations | undefined;
  /** Provider extensions. */
  _meta?: Record<string, unknown> | undefined;
};

type Icon = {
  /** URL or data URI of the image. */
  src: string;
  mimeType?: string | undefined;
  /** Sizes such as "48x48", or "any" for scalable formats. */
  sizes?: string[] | undefined;
  /** Background the icon is designed for. */
  theme?: "light" | "dark" | undefined;
};

type ResourceContents = {
  uri: string;
  mimeType?: string | undefined;
  _meta?: Record<string, unknown> | undefined;
};

/** One block of the content returned by an MCP tool. */
export type McpContentBlock =
  | (BlockMetadata & { type: "text"; text: string })
  /** `data` is base64. */
  | (BlockMetadata & { type: "image"; data: string; mimeType: string })
  | (BlockMetadata & { type: "audio"; data: string; mimeType: string })
  /** A resource the client can read from the server, without its contents. */
  | (BlockMetadata & {
      type: "resource_link";
      uri: string;
      name: string;
      title?: string | undefined;
      description?: string | undefined;
      mimeType?: string | undefined;
      /** Size in bytes, when known. */
      size?: number | undefined;
      icons?: Icon[] | undefined;
    })
  /** A resource embedded with its contents; `blob` is base64. */
  | (BlockMetadata & {
      type: "resource";
      resource: ResourceContents & ({ text: string } | { blob: string });
    });
