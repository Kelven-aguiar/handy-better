import React from "react";
import { useTranslation } from "react-i18next";
import { ToggleSwitch } from "../ui/ToggleSwitch";
import { useSettings } from "../../hooks/useSettings";
import { useOsType } from "../../hooks/useOsType";

interface InsertIntoCapturedTargetProps {
  descriptionMode?: "inline" | "tooltip";
  grouped?: boolean;
}

export const InsertIntoCapturedTarget: React.FC<InsertIntoCapturedTargetProps> =
  React.memo(({ descriptionMode = "tooltip", grouped = false }) => {
    const { t } = useTranslation();
    const { getSetting, updateSetting, isUpdating } = useSettings();
    const osType = useOsType();

    const enabled = getSetting("insert_into_captured_target") ?? true;

    if (osType !== "windows") {
      return null;
    }

    return (
      <ToggleSwitch
        checked={enabled}
        onChange={(enabled) =>
          updateSetting("insert_into_captured_target", enabled)
        }
        isUpdating={isUpdating("insert_into_captured_target")}
        label={t("settings.debug.insertIntoCapturedTarget.label")}
        description={t("settings.debug.insertIntoCapturedTarget.description")}
        descriptionMode={descriptionMode}
        grouped={grouped}
      />
    );
  });
