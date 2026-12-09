"""Serialization compatibility for validated generated protocol defaults."""

from enum import Enum
from typing import Any

from pydantic import BaseModel, RootModel, SerializationInfo, ValidationError, model_serializer


def _wire_key(model: BaseModel, name: str, by_alias: bool | None) -> str:
    alias = type(model).model_fields[name].serialization_alias
    if by_alias is None:
        by_alias = model.model_config.get("serialize_by_alias", False)
    return alias if by_alias and alias is not None else name


def _same_explicit_fields(value: Any, default: Any) -> bool:
    # Pydantic value equality doesn't distinguish an explicit assignment of a
    # default-valued field from omission. Keep those assignments on the wire.
    if isinstance(value, BaseModel) and isinstance(default, BaseModel):
        return value.model_fields_set == default.model_fields_set and _same_explicit_fields(
            vars(value), vars(default)
        )
    if isinstance(value, dict) and isinstance(default, dict):
        return all(_same_explicit_fields(item, default.get(key)) for key, item in value.items())
    if isinstance(value, (list, tuple)) and isinstance(default, (list, tuple)):
        return all(_same_explicit_fields(item, other) for item, other in zip(value, default, strict=False))
    return True


def _default_shape(default: Any, dumped: Any, by_alias: bool | None) -> Any:
    if isinstance(default, RootModel):
        return _default_shape(default.root, dumped, by_alias)
    if isinstance(default, BaseModel) and isinstance(dumped, dict):
        fields = {_wire_key(default, name, by_alias): name for name in type(default).model_fields}
        return {
            key: _default_shape(getattr(default, fields[key]), item, by_alias)
            if key in fields else item
            for key, item in dumped.items()
            if key not in fields or fields[key] in default.model_fields_set
        }
    if isinstance(default, dict) and isinstance(dumped, dict):
        return {
            key: _default_shape(default.get(key), item, by_alias) for key, item in dumped.items()
        }
    # If serialization filtered indices, it has already compacted the sequence;
    # don't apply a default shape to the wrong element.
    if isinstance(default, (list, tuple)) and isinstance(dumped, (list, tuple)):
        if len(default) == len(dumped):
            items = [_default_shape(shape, item, by_alias) for shape, item in zip(default, dumped, strict=False)]
            return tuple(items) if isinstance(dumped, tuple) else items
    return dumped


class WireDefaultModel(BaseModel):
    @model_serializer(mode="wrap")
    def _serialize_protocol_defaults(self, handler, info: SerializationInfo):
        # Always let Pydantic serialize the real typed fields and user filters.
        # Restore the original wire shape only for omitted, unchanged defaults.
        dumped = handler(self)
        for name, field in type(self).model_fields.items():
            if not field.validate_default or name in self.model_fields_set:
                continue
            key = _wire_key(self, name, info.by_alias)
            if key not in dumped:
                continue
            value = getattr(self, name)
            raw = field.default
            if isinstance(value, BaseModel) and field.default_factory is None:
                try:
                    default = type(value).model_validate(raw)
                except ValidationError:
                    continue
                if value != default or not _same_explicit_fields(value, default):
                    continue
                if info.exclude_defaults:
                    del dumped[key]
                else:
                    dumped[key] = _default_shape(default, dumped[key], info.by_alias)
            elif isinstance(value, Enum) and value.value == raw:
                if info.exclude_defaults:
                    del dumped[key]
                elif isinstance(dumped[key], Enum):
                    dumped[key] = dumped[key].value
            elif (
                isinstance(value, list)
                and all(isinstance(item, Enum) for item in value)
                and [item.value for item in value] == raw
            ):
                if info.exclude_defaults:
                    del dumped[key]
                else:
                    dumped[key] = [
                        item.value if isinstance(item, Enum) else item for item in dumped[key]
                    ]
        return dumped
