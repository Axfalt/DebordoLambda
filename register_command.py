#!/usr/bin/env python3
"""
Script pour enregistrer les commandes slash Discord ("debordo", "estimation25", "register-key"…).
Exécuter une seule fois après avoir créé l'application Discord (ou à chaque modification de commande).

Usage:
    python register_command.py

Variables d'environnement requises:
    DISCORD_BOT_TOKEN: Token du bot Discord
    DISCORD_APPLICATION_ID: ID de l'application Discord
"""

import os
import requests

BOT_TOKEN = os.environ.get("DISCORD_BOT_TOKEN", "")
APPLICATION_ID = os.environ.get("DISCORD_APPLICATION_ID", "")

if not BOT_TOKEN or not APPLICATION_ID:
    print("❌ Veuillez définir DISCORD_BOT_TOKEN et DISCORD_APPLICATION_ID")
    exit(1)

url = f"https://discord.com/api/v10/applications/{APPLICATION_ID}/commands"

commands = [
    {
        "name": "debordo",
        "description": "Calcule la probabilité de débordement d'une ville",
        "options": [
            {
                "name": "defense",
                "description": "Valeur de défense de la ville (ou utilisez risque)",
                "type": 4,  # INTEGER
                "required": False
            },
            {
                "name": "risque",
                "description": "Risque de mort visé en % (ex. 5%), à la place de defense : calcule la défense nécessaire",
                "type": 3,  # STRING, pour accepter le signe %
                "required": False
            },
            {
                "name": "tdg_min",
                "description": "Estimation minimale de la TDG",
                "type": 4,  # INTEGER
                "required": False
            },
            {
                "name": "tdg_max",
                "description": "Estimation maximale de la TDG",
                "type": 4,  # INTEGER
                "required": False
            },
            {
                "name": "min_def",
                "description": "Défense minimale en maison",
                "type": 4,  # INTEGER
                "required": False
            },
            {
                "name": "nb_drapo",
                "description": "Nombre de drapeaux (défaut: 0, fonctionnalité legacy)",
                "type": 4,  # INTEGER
                "required": False
            },
            {
                "name": "day",
                "description": "Jour de la simulation (défaut: 1)",
                "type": 4,  # INTEGER
                "required": False
            },
            {
                "name": "iterations",
                "description": "Nombre d'itérations (défaut: 10000)",
                "type": 4,  # INTEGER
                "required": False
            },
            {
                "name": "reactor",
                "description": "Le réacteur est-il construit? (défaut: false)",
                "type": 5,  # BOOLEAN
                "required": False
            },
            {
                "name": "nb_hab",
                "description": "Nombre de personnes en ville (défaut: 40)",
                "type": 4,  # INTEGER
                "required": False
            },
            {
                "name": "interactive",
                "description": "Ouvrir un formulaire (modal) pré-rempli pour ajuster la configuration (défaut: false)",
                "type": 5,  # BOOLEAN
                "required": False
            }
        ]
    },
    {
        "name": "debordo-complete",
        "description": "Simulation détaillée avec risque de mort par citoyen",
        "options": [
            {
                "name": "defense",
                "description": "Valeur de défense de la ville",
                "type": 4,  # INTEGER
                "required": False
            },
            {
                "name": "tdg_min",
                "description": "Estimation minimale de la TDG",
                "type": 4,  # INTEGER
                "required": False
            },
            {
                "name": "tdg_max",
                "description": "Estimation maximale de la TDG",
                "type": 4,  # INTEGER
                "required": False
            },
            {
                "name": "min_def",
                "description": "Défense minimale en maison",
                "type": 4,  # INTEGER
                "required": False
            },
            {
                "name": "nb_drapo",
                "description": "Nombre de drapeaux (défaut: 0, fonctionnalité legacy)",
                "type": 4,  # INTEGER
                "required": False
            },
            {
                "name": "day",
                "description": "Jour de la simulation (défaut: 1)",
                "type": 4,  # INTEGER
                "required": False
            },
            {
                "name": "iterations",
                "description": "Nombre d'itérations (défaut: 10000)",
                "type": 4,  # INTEGER
                "required": False
            },
            {
                "name": "reactor",
                "description": "Le réacteur est-il construit? (défaut: false)",
                "type": 5,  # BOOLEAN
                "required": False
            },
            {
                "name": "nb_hab",
                "description": "Nombre de personnes en ville (défaut: 40)",
                "type": 4,  # INTEGER
                "required": False
            },
            {
                "name": "defenses",
                "description": "Défenses nominatives (ex: 'Axfalt:15, Bob:8')",
                "type": 3,  # STRING
                "required": False
            },
            {
                "name": "home_bonus",
                "description": "Bonus de défense fixe appliqué à chaque maison (ex: 4)",
                "type": 4,  # INTEGER
                "required": False
            }
        ]
    },
    {
        # Clic droit sur un message > Applications : lit la capture jointe au message
        "name": "Simuler depuis la capture",
        "type": 3  # MESSAGE
    },
    {
        "name": "reparo",
        "description": "Estime les dégâts de réparation nécessaires après une attaque",
        "options": [
            {
                "name": "defense",
                "description": "Défense totale de la ville (requise sans clé API)",
                "type": 4,  # INTEGER
                "required": False
            },
            {
                "name": "veille",
                "description": "Défense apportée par les citoyens de garde cette nuit (défaut: 0, personne ne garde)",
                "type": 4,  # INTEGER
                "required": False
            },
            {
                "name": "tdg_min",
                "description": "Estimation minimale de la TDG",
                "type": 4,  # INTEGER
                "required": False
            },
            {
                "name": "tdg_max",
                "description": "Estimation maximale de la TDG",
                "type": 4,  # INTEGER
                "required": False
            },
            {
                "name": "iterations",
                "description": "Nombre d'itérations (défaut: 10000)",
                "type": 4,  # INTEGER
                "required": False
            },
            {
                "name": "no_api",
                "description": "Ignorer la clé API enregistrée et utiliser les valeurs manuelles/par défaut (défaut: false)",
                "type": 5,  # BOOLEAN
                "required": False
            }
        ]
    },
    {
        "name": "estimation25",
        "description": "Trouve la seed de la tour de guet et la plage d'attaque exacte",
        "options": [
            {
                "name": "town_id",
                "description": "Identifiant de la ville (relevés MyHordes Optimizer, sans clé API)",
                "type": 4,  # INTEGER
                "required": False
            },
            {
                "name": "day",
                "description": "Jour actuel de la ville (requis avec town_id sans clé API)",
                "type": 4,  # INTEGER
                "required": False
            },
            {
                "name": "demain",
                "description": "Estimer l'attaque de demain (relevés J+1 du planificateur) (défaut: false)",
                "type": 5,  # BOOLEAN
                "required": False
            },
            {
                "name": "ames",
                "description": "Âmes rouges en ville (défaut: 0)",
                "type": 4,  # INTEGER
                "required": False
            },
            {
                "name": "ames_veille",
                "description": "Âmes rouges lors des relevés J+1 de la veille (défaut: comme ames)",
                "type": 4,  # INTEGER
                "required": False
            },
            {
                "name": "penalite",
                "description": "Pénalité par âme rouge (défaut: 0.04, 0.02 avec l'âme bleue niveau 2)",
                "type": 10,  # NUMBER
                "required": False
            },
            {
                "name": "penalite_veille",
                "description": "Pénalité par âme rouge lors des relevés J+1 de la veille (défaut: comme penalite)",
                "type": 10,  # NUMBER
                "required": False
            },
            {
                "name": "ames_max",
                "description": "Plafond du facteur des âmes rouges (défaut: 1.2, 666 en Pandémonium)",
                "type": 10,  # NUMBER
                "required": False
            },
            {
                "name": "no_api",
                "description": "Ignorer la clé API enregistrée (défaut: false)",
                "type": 5,  # BOOLEAN
                "required": False
            },
            {
                "name": "coller",
                "description": "Coller les relevés dans un formulaire au lieu de les récupérer (défaut: false)",
                "type": 5,  # BOOLEAN
                "required": False
            }
        ]
    },
    {
        "name": "register-key",
        "description": "Enregistre votre ExternalID MyHordes (chiffré) : sert aussi à lire vos relevés Gest'Hordes",
        "options": []
    },
    {
        "name": "estimation25-sync",
        "description": "Copie par /estimation25 des relevés manquants entre MyHordes Optimizer et Gest'Hordes",
        "options": [
            {
                "name": "mode",
                "description": "off : jamais, dry : simulation (défaut), on : écrit une fois la seed trouvée",
                "type": 3,  # STRING
                "required": True,
                "choices": [
                    {"name": "off (désactivée)", "value": "off"},
                    {"name": "dry (simulation)", "value": "dry"},
                    {"name": "on (écrit)", "value": "on"}
                ]
            }
        ]
    }
]

headers = {
    "Authorization": f"Bot {BOT_TOKEN}",
    "Content-Type": "application/json"
}

# Utiliser PUT pour écraser/enregistrer toutes les commandes globales à la fois
response = requests.put(url, json=commands, headers=headers)

if response.status_code in (200, 201):
    print("✅ Commandes slash enregistrées avec succès!")
    print(f"   Réponse: {response.json()}")
else:
    print(f"❌ Erreur lors de l'enregistrement: {response.status_code}")
    print(f"   Réponse: {response.text}")
