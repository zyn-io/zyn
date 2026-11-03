defmodule Den.Notes do
  @moduledoc """
  The notebook store: sealed items the den keeps for a device and its linked
  devices, and cannot open. An item is a random id (64 hex), a write secret
  of which the den keeps only the SHA-256, and numbered versions of sealed
  bytes. A write names the version it changes, so two devices cannot
  overwrite each other unseen. Notes are not under `retention_days` and the
  sweeper does not touch them.
  """
  import Ecto.Query
  alias Den.Repo

  @hex ~r/\A[0-9a-f]{64}\z/

  @doc """
  Writes `bytes` as the next version of `id`, which `base` names as the one
  being changed (0 for a new item). Returns the new version.
  """
  def put(id, write, base, bytes) when is_binary(id) and is_binary(write) and is_integer(base) and is_binary(bytes) do
    cond do
      not (id =~ @hex) or not (write =~ @hex) -> {:error, :forbidden}
      byte_size(bytes) > Den.Limits.get(:note_max) -> {:error, :size}
      true -> write_version(id, hash(write), base, bytes)
    end
  end

  def put(_, _, _, _), do: {:error, :forbidden}

  defp write_version(id, h, base, bytes) do
    Repo.transaction(fn ->
      case Repo.one(from n in "notes", where: n.id == ^id, select: {n.version, n.write_hash}) do
        nil when base != 0 ->
          Repo.rollback({:conflict, 0})

        nil ->
          add(id, 1, bytes, fn now -> Repo.insert_all("notes", [%{id: id, version: 1, write_hash: h, updated_at: now}]) end)

        {version, kept} ->
          cond do
            not Plug.Crypto.secure_compare(kept, h) -> Repo.rollback(:forbidden)
            base != version -> Repo.rollback({:conflict, version})
            true -> add(id, version + 1, bytes, fn now -> Repo.update_all(from(n in "notes", where: n.id == ^id), set: [version: version + 1, updated_at: now]) end)
          end
      end
    end)
    |> case do
      {:ok, v} -> {:ok, v}
      {:error, {:conflict, current}} -> {:error, :conflict, current}
      {:error, e} -> {:error, e}
    end
  end

  # Inside the transaction: the den's room, the version row, the item row,
  # then the versions the thinning rule (`thin/3`) does not keep dropped.
  defp add(id, version, bytes, item) do
    if total() + byte_size(bytes) > Den.Limits.get(:notes_bytes), do: Repo.rollback(:full)
    now = Den.Rooms.now()
    item.(now)
    Repo.insert_all("note_versions", [%{id: id, version: version, bytes: bytes, size: byte_size(bytes), made_at: now}])
    made = Repo.all(from v in "note_versions", where: v.id == ^id, select: {v.version, type(v.made_at, :utc_datetime)})
    drop = thin(made, now, Den.Limits.get(:note_versions))
    if drop != [], do: Repo.delete_all(from v in "note_versions", where: v.id == ^id and v.version in ^drop)
    version
  end

  @doc """
  Of an item's versions (`{version, made_at}`), the ones to drop: every one
  but the newest `keep`, the newest of each hour of the last 48 hours and the
  newest of each day of the last 90 days (by when each was made, UTC). A day
  of edits keeps its last state, and a long session does not push out last
  week.
  """
  def thin(made, now, keep) do
    newest = made |> Enum.sort_by(&elem(&1, 0), :desc)
    kept =
      MapSet.new(Enum.take(newest, keep), &elem(&1, 0))
      |> MapSet.union(last_of(newest, DateTime.add(now, -48, :hour), fn t -> {DateTime.to_date(t), t.hour} end))
      |> MapSet.union(last_of(newest, DateTime.add(now, -90, :day), &DateTime.to_date/1))

    for {v, _} <- newest, not MapSet.member?(kept, v), do: v
  end

  # The newest version in each bucket of those made since `since`.
  defp last_of(newest, since, bucket) do
    newest
    |> Enum.filter(fn {_, t} -> DateTime.compare(t, since) != :lt end)
    |> Enum.uniq_by(fn {_, t} -> bucket.(t) end)
    |> MapSet.new(&elem(&1, 0))
  end

  @doc "A kept version of `id` (a number, or `:latest`)."
  def get(id, version) when is_binary(id) do
    q =
      case version do
        :latest -> from v in "note_versions", where: v.id == ^id, order_by: [desc: v.version], limit: 1
        n when is_integer(n) -> from v in "note_versions", where: v.id == ^id and v.version == ^n
      end

    case Repo.one(from v in q, select: %{version: v.version, bytes: v.bytes, at: type(v.made_at, :utc_datetime)}) do
      nil -> :error
      row -> {:ok, row}
    end
  end

  @doc "The kept versions of `id`, newest first."
  def versions(id) do
    Repo.all(from v in "note_versions", where: v.id == ^id, order_by: [desc: v.version], select: %{version: v.version, size: v.size, at: type(v.made_at, :utc_datetime)})
  end

  @doc "The latest version of each of `ids` that exists."
  def latest(ids) do
    Repo.all(from n in "notes", where: n.id in ^ids, select: {n.id, n.version}) |> Map.new()
  end

  @doc """
  Removes `id` and every version, given its write secret. An id that is not
  there is fine. With `version` (not nil), only while the item is at that
  version: otherwise `{:error, :conflict, current}`, so a device deletes
  nothing written since it last read the item.
  """
  def delete(id, write, version \\ nil)

  def delete(id, write, version) when is_binary(id) and is_binary(write) and (is_nil(version) or is_integer(version)) do
    if id =~ @hex and write =~ @hex do
      h = hash(write)

      Repo.transaction(fn ->
        case Repo.one(from n in "notes", where: n.id == ^id, select: {n.version, n.write_hash}) do
          nil ->
            :ok

          {current, kept} ->
            cond do
              not Plug.Crypto.secure_compare(kept, h) -> Repo.rollback(:forbidden)
              version != nil and version != current -> Repo.rollback({:conflict, current})
              true ->
                Repo.delete_all(from v in "note_versions", where: v.id == ^id)
                Repo.delete_all(from n in "notes", where: n.id == ^id)
                :ok
            end
        end
      end)
      |> case do
        {:ok, :ok} -> :ok
        {:error, {:conflict, current}} -> {:error, :conflict, current}
        {:error, e} -> {:error, e}
      end
    else
      {:error, :forbidden}
    end
  end

  def delete(_, _, _), do: {:error, :forbidden}

  @doc "Bytes of all kept versions."
  def total, do: Repo.one(from v in "note_versions", select: coalesce(sum(v.size), 0)) |> trunc_int()

  defp trunc_int(n) when is_integer(n), do: n
  defp trunc_int(%Decimal{} = d), do: Decimal.to_integer(d)

  defp hash(write), do: :crypto.hash(:sha256, write) |> Base.encode16(case: :lower)
end
