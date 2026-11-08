/// Base class for everything the SDK throws about the node.
export class ZynError extends Error {
  override name = 'ZynError';
}

/// The node could not be reached, answered with a bad HTTP status, or timed out.
export class ZynTransportError extends ZynError {
  override name = 'ZynTransportError';
  /// True when a write may still have reached the chain (a timeout). Do not
  /// resend without checking: the holder may trade twice.
  readonly mayHaveApplied: boolean;
  constructor(message: string, mayHaveApplied = false) {
    super(message);
    this.mayHaveApplied = mayHaveApplied;
  }
}

/// The node answered, but not with a well-formed JSON-RPC response, or with
/// a result of the wrong shape.
export class ZynProtocolError extends ZynError {
  override name = 'ZynProtocolError';
}

/// The node returned a JSON-RPC `error`: a request it refused before the VM saw it.
export class ZynRpcError extends ZynError {
  override name = 'ZynRpcError';
  readonly code: number | undefined;
  constructor(message: string, code?: number) {
    super(message);
    this.code = code;
  }
}

/// The frame was accepted and the VM refused the intent (a `Refused` receipt).
export class ZynRejected extends ZynError {
  override name = 'ZynRejected';
  readonly reason: string;
  constructor(reason: string) {
    super(`the chain refused: ${reason}`);
    this.reason = reason;
  }
}
